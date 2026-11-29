//! Persistent DXGI Desktop Duplication, one duplication per attached output,
//! one D3D11 device per adapter that owns an output.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;
use wm_core::Rect;

use crate::d3d::Device;
use crate::pixels::copy_opaque;

/// First frame after (re)creating a duplication must arrive within this.
const FIRST_FRAME_WAIT: Duration = Duration::from_millis(100);
/// After a failed (re)open, use GDI for this long before trying DDA again.
const RETRY_BACKOFF: Duration = Duration::from_millis(750);

struct Output {
    name: String,
    rect: Rect,
    output: IDXGIOutput1,
    dev: Device,
    dup: Option<IDXGIOutputDuplication>,
    rotation: DXGI_MODE_ROTATION,
    /// CPU-readable copy of the last desktop image (survives WAIT_TIMEOUT);
    /// one GPU copy per new frame, cropped while mapping.
    staging: Option<ID3D11Texture2D>,
    tex: (u32, u32),
    seq: u64,
    fresh: bool,
    retry_at: Option<Instant>,
}

fn is(e: &windows::core::Error, c: windows::core::HRESULT) -> bool {
    e.code() == c
}

impl Output {
    fn open(&mut self) -> Result<()> {
        self.dup = None;
        let dup = unsafe {
            match self.output.cast::<IDXGIOutput5>() {
                Ok(o5) => o5
                    .DuplicateOutput1(&self.dev.dev, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM])
                    .or_else(|_| self.output.DuplicateOutput(&self.dev.dev)),
                Err(_) => self.output.DuplicateOutput(&self.dev.dev),
            }
        }
        .with_context(|| format!("DuplicateOutput {}", self.name))?;
        self.rotation = unsafe { dup.GetDesc() }.Rotation;
        self.dup = Some(dup);
        self.fresh = true;
        let deadline = Instant::now() + FIRST_FRAME_WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if self.acquire(left.as_millis() as u32)? || left.is_zero() {
                break;
            }
        }
        if self.fresh {
            self.dup = None;
            bail!("DDA returned no frame for {} within {} ms", self.name, FIRST_FRAME_WAIT.as_millis());
        }
        Ok(())
    }

    /// Returns Ok(true) when a new desktop image was copied into `staging`.
    fn acquire(&mut self, timeout_ms: u32) -> Result<bool> {
        let dup = self.dup.as_ref().context("no duplication")?;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match unsafe { dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if is(&e, DXGI_ERROR_WAIT_TIMEOUT) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        let r = (|| -> Result<bool> {
            if info.LastPresentTime == 0 && !self.fresh && self.staging.is_some() {
                return Ok(false);
            }
            let tex: ID3D11Texture2D = res.as_ref().context("no desktop resource")?.cast()?;
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { tex.GetDesc(&mut d) };
            if d.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                bail!("DDA format {:?} is not BGRA8", d.Format);
            }
            if self.staging.is_none() || self.tex != (d.Width, d.Height) {
                self.staging = Some(self.dev.texture(d.Width, d.Height, true)?);
                self.tex = (d.Width, d.Height);
            }
            unsafe { self.dev.ctx.CopyResource(self.staging.as_ref().unwrap(), &tex) };
            self.seq += 1;
            self.fresh = false;
            Ok(true)
        })();
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        r
    }

    fn refresh(&mut self) -> Result<()> {
        if let Some(t) = self.retry_at
            && Instant::now() < t {
                bail!("DDA backoff for {}", self.name);
            }
        let r = (|| -> Result<()> {
            if self.dup.is_none() {
                self.open()?;
            }
            match self.acquire(0) {
                Ok(_) => Ok(()),
                Err(e) => {
                    let lost = e.downcast_ref::<windows::core::Error>().is_some_and(|w| {
                        is(w, DXGI_ERROR_ACCESS_LOST) || is(w, DXGI_ERROR_INVALID_CALL)
                    });
                    if !lost {
                        return Err(e);
                    }
                    self.open()
                }
            }
        })();
        self.retry_at = if r.is_err() { Some(Instant::now() + RETRY_BACKOFF) } else { None };
        r
    }

    /// Copy `sub` (virtual-desktop, inside self.rect) into `buf` at (dx, dy).
    fn grab(&mut self, sub: Rect, buf: &mut [u8], stride: usize, dx: usize, dy: usize) -> Result<()> {
        self.refresh()?;
        let local = sub.offset(-self.rect.left, -self.rect.top);
        let (w, h) = (local.width() as usize, local.height() as usize);
        let staging = self.staging.clone().context("no frame")?;
        let rot = self.rotation;
        let (tw, th) = (self.tex.0 as usize, self.tex.1 as usize);
        if rot == DXGI_MODE_ROTATION_IDENTITY || rot == DXGI_MODE_ROTATION_UNSPECIFIED {
            let (x0, y0) = (local.left as usize, local.top as usize);
            if x0 + w > tw || y0 + h > th {
                bail!("output {} texture {tw}x{th} smaller than its desktop rect", self.name);
            }
            return self.dev.read(&staging, (x0 + w) as u32, (y0 + h) as u32, |y, row| {
                if y >= y0 {
                    let o = (dy + y - y0) * stride + dx * 4;
                    copy_opaque(&mut buf[o..o + w * 4], &row[x0 * 4..]);
                }
            });
        }
        // Rotated output: the duplicated image is in panel orientation.
        let mut full = vec![0u8; tw * th * 4];
        self.dev.read(&staging, tw as u32, th as u32, |y, row| full[y * tw * 4..(y + 1) * tw * 4].copy_from_slice(row))?;
        for y in 0..h {
            for x in 0..w {
                let (sx, sy) = rotate_src(rot, local.left as usize + x, local.top as usize + y, tw, th);
                let s = (sy * tw + sx) * 4;
                let o = (dy + y) * stride + (dx + x) * 4;
                buf[o..o + 3].copy_from_slice(&full[s..s + 3]);
                buf[o + 3] = 255;
            }
        }
        Ok(())
    }
}

/// Texture pixel shown at desktop-oriented pixel (x, y) of a rotated output
/// whose texture is tw x th.
fn rotate_src(rot: DXGI_MODE_ROTATION, x: usize, y: usize, tw: usize, th: usize) -> (usize, usize) {
    match rot {
        DXGI_MODE_ROTATION_ROTATE90 => (y, th - 1 - x),
        DXGI_MODE_ROTATION_ROTATE180 => (tw - 1 - x, th - 1 - y),
        DXGI_MODE_ROTATION_ROTATE270 => (tw - 1 - y, x),
        _ => (x, y),
    }
}

#[derive(Default)]
pub struct Dda {
    outputs: Vec<Output>,
    fingerprint: Vec<Rect>,
    /// Set once DDA proved unusable for this process (no outputs, no frames).
    pub degraded: Option<String>,
    enum_retry_at: Option<Instant>,
}

// COM pointers are only touched under the Capturer mutex.
unsafe impl Send for Dda {}

fn monitor_fingerprint() -> Vec<Rect> {
    let mut v: Vec<Rect> = wm_core::win::monitors().iter().map(|m| m.rect).collect();
    v.sort_by_key(|r| (r.left, r.top));
    v
}

impl Dda {
    fn enumerate(&mut self) -> Result<()> {
        self.outputs.clear();
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1")?;
        let mut i = 0;
        loop {
            let adapter = match unsafe { factory.EnumAdapters1(i) } {
                Ok(a) => a,
                Err(e) if is(&e, DXGI_ERROR_NOT_FOUND) => break,
                Err(e) => return Err(e.into()),
            };
            i += 1;
            let mut outs = Vec::new();
            let mut j = 0;
            while let Ok(o) = unsafe { adapter.EnumOutputs(j) } {
                j += 1;
                let Ok(d) = (unsafe { o.GetDesc() }) else { continue };
                if d.AttachedToDesktop.as_bool() {
                    outs.push((o, d));
                }
            }
            if outs.is_empty() {
                continue;
            }
            let dev = match Device::new(Some(&adapter.cast::<IDXGIAdapter>()?), false) {
                Ok(d) => d,
                Err(_) => continue,
            };
            for (o, d) in outs {
                let r = d.DesktopCoordinates;
                self.outputs.push(Output {
                    name: wm_core::text::from_wide(&d.DeviceName),
                    rect: Rect::new(r.left, r.top, r.right, r.bottom),
                    output: o.cast()?,
                    dev: dev.clone(),
                    dup: None,
                    rotation: d.Rotation,
                    staging: None,
                    tex: (0, 0),
                    seq: 0,
                    fresh: true,
                    retry_at: None,
                });
            }
        }
        if self.outputs.is_empty() {
            bail!("no DXGI output attached to the desktop");
        }
        Ok(())
    }

    /// (Re)enumerate when the monitor layout changed.
    fn ensure(&mut self) -> Result<()> {
        if let Some(d) = &self.degraded {
            bail!("DDA degraded: {d}");
        }
        let fp = monitor_fingerprint();
        if self.outputs.is_empty() || fp != self.fingerprint {
            if let Some(t) = self.enum_retry_at
                && Instant::now() < t && fp == self.fingerprint {
                    bail!("DDA enumeration backoff");
                }
            self.fingerprint = fp;
            if let Err(e) = self.enumerate() {
                self.enum_retry_at = Some(Instant::now() + RETRY_BACKOFF);
                return Err(e);
            }
            self.enum_retry_at = None;
        }
        Ok(())
    }

    /// Create every duplication now; marks DDA degraded when none yields frames.
    pub fn warm_up(&mut self) -> Result<()> {
        self.ensure()?;
        let mut ok = 0;
        let mut last_err = None;
        for o in &mut self.outputs {
            match o.refresh() {
                Ok(()) => ok += 1,
                Err(e) => last_err = Some(e),
            }
        }
        if ok == 0 {
            let e = last_err.unwrap_or_else(|| anyhow!("no outputs"));
            if e.to_string().contains("no frame") {
                self.degraded = Some(e.to_string());
            }
            return Err(e);
        }
        Ok(())
    }


    /// Capture `rect` into a rect-sized BGRA buffer (pre-filled by the caller
    /// with opaque black). Errors when any intersecting output fails.
    pub fn capture_into(&mut self, rect: Rect, buf: &mut [u8]) -> Result<()> {
        self.ensure()?;
        let stride = rect.width() as usize * 4;
        let mut any = false;
        for o in &mut self.outputs {
            let sub = rect.intersect(&o.rect);
            if sub.is_empty() {
                continue;
            }
            any = true;
            if let Err(e) = o.grab(sub, buf, stride, (sub.left - rect.left) as usize, (sub.top - rect.top) as usize) {
                if e.to_string().contains("no frame") && o.seq == 0 {
                    // never produced a single frame: VM/RDP empty-frame case (#371)
                    self.degraded = Some(e.to_string());
                }
                return Err(e);
            }
        }
        if !any {
            // nothing on screen: all black is the correct answer
        }
        Ok(())
    }

    /// Fraction of `rect` covered by outputs (1.0 = fully on screen).
    pub fn covers(&self, rect: &Rect) -> bool {
        let a: i64 = self.outputs.iter().map(|o| rect.intersect(&o.rect).area()).sum();
        a == rect.area()
    }


    /// Drop every duplication (e.g. after WM_DISPLAYCHANGE); recreated lazily.
    pub fn reset(&mut self) {
        self.outputs.clear();
        self.fingerprint.clear();
    }

}

/// The adapter driving the primary monitor (the one at the desktop origin),
/// so WGC textures never cross adapters.
pub fn primary_adapter() -> Option<IDXGIAdapter> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut first = None;
    for i in 0.. {
        let Ok(a) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        let mut j = 0;
        while let Ok(o) = unsafe { a.EnumOutputs(j) } {
            j += 1;
            if let Ok(d) = unsafe { o.GetDesc() } {
                let r = d.DesktopCoordinates;
                if d.AttachedToDesktop.as_bool() {
                    if r.left == 0 && r.top == 0 {
                        return a.cast().ok();
                    }
                    if first.is_none() {
                        first = a.cast().ok();
                    }
                }
            }
        }
    }
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_maps_corners() {
        // texture 4x2 (panel), desktop 2x4 for 90/270
        assert_eq!(rotate_src(DXGI_MODE_ROTATION_ROTATE90, 0, 0, 4, 2), (0, 1));
        assert_eq!(rotate_src(DXGI_MODE_ROTATION_ROTATE270, 0, 0, 4, 2), (3, 0));
        assert_eq!(rotate_src(DXGI_MODE_ROTATION_ROTATE180, 0, 0, 4, 2), (3, 1));
        assert_eq!(rotate_src(DXGI_MODE_ROTATION_IDENTITY, 1, 1, 4, 2), (1, 1));
    }
}
