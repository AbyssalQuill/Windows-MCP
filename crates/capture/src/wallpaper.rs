//! Desktop background from IDesktopWallpaper (per monitor path + position +
//! background colour), decoded with WIC and rendered once per monitor.
//! Cached; re-validated at most every `RECHECK` (path or file mtime change
//! invalidates).

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Shell::*;
use windows::core::PCWSTR;
use wm_core::Rect;

use crate::region::Region;

const RECHECK: Duration = Duration::from_secs(2);

#[derive(Clone, PartialEq, Eq, Debug)]
struct Key {
    mons: Vec<(Rect, String, Option<SystemTime>)>,
    pos: i32,
    bg: u32,
}

#[derive(Default)]
pub struct Wallpaper {
    checked: Option<Instant>,
    key: Option<Key>,
    /// Rendered background per monitor rect (opaque BGRA, monitor-sized).
    rendered: Vec<(Rect, Vec<u8>)>,
    bg: [u8; 4],
    decoded: HashMap<String, (Option<SystemTime>, u32, u32, Vec<u8>)>,
}

unsafe impl Send for Wallpaper {}

fn take(p: windows::core::PWSTR) -> String {
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

fn read_key() -> Result<Key> {
    crate::com_init();
    let dw: IDesktopWallpaper = unsafe { CoCreateInstance(&DesktopWallpaper, None, CLSCTX_ALL) }.context("IDesktopWallpaper")?;
    unsafe {
        let pos = dw.GetPosition().map(|p| p.0).unwrap_or(DWPOS_FILL.0);
        let bg = dw.GetBackgroundColor().map(|c| c.0).unwrap_or(0);
        let n = dw.GetMonitorDevicePathCount()?;
        let mut mons = Vec::new();
        for i in 0..n {
            let Ok(id) = dw.GetMonitorDevicePathAt(i) else { continue };
            let r = dw.GetMonitorRECT(PCWSTR(id.0));
            let path = dw.GetWallpaper(PCWSTR(id.0)).map(take).unwrap_or_default();
            take(id);
            if let Ok(r) = r {
                let rect = Rect::new(r.left, r.top, r.right, r.bottom);
                if !rect.is_empty() {
                    let mt = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
                    mons.push((rect, path, mt));
                }
            }
        }
        Ok(Key { mons, pos, bg })
    }
}

fn decode(path: &str) -> Result<(u32, u32, Vec<u8>)> {
    crate::com_init();
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let wpath: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        let dec = wic.CreateDecoderFromFilename(PCWSTR(wpath.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
        let frame = dec.GetFrame(0)?;
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut w, mut h) = (0, 0);
        conv.GetSize(&mut w, &mut h)?;
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        conv.CopyPixels(std::ptr::null(), w * 4, &mut buf)?;
        crate::pixels::force_opaque(&mut buf);
        Ok((w, h, buf))
    }
}

/// Source crop (l, t, w, h) and destination rect (monitor-local) for one
/// monitor; None for tile mode.
fn placement(pos: i32, iw: f64, ih: f64, mon: Rect, span: Rect) -> Option<((f64, f64, f64, f64), Rect)> {
    let (mw, mh) = (mon.width() as f64, mon.height() as f64);
    let full = Rect::new(0, 0, mon.width(), mon.height());
    match DESKTOP_WALLPAPER_POSITION(pos) {
        DWPOS_TILE => None,
        DWPOS_STRETCH => Some(((0.0, 0.0, iw, ih), full)),
        DWPOS_FIT => {
            let s = (mw / iw).min(mh / ih);
            let (w, h) = ((iw * s).round() as i32, (ih * s).round() as i32);
            let (x, y) = ((mon.width() - w) / 2, (mon.height() - h) / 2);
            Some(((0.0, 0.0, iw, ih), Rect::from_xywh(x, y, w, h)))
        }
        DWPOS_CENTER => {
            let (x, y) = ((mw - iw) / 2.0, (mh - ih) / 2.0);
            let dst = Rect::from_xywh(x.floor() as i32, y.floor() as i32, iw as i32, ih as i32).intersect(&full);
            let crop = ((dst.left as f64 - x), (dst.top as f64 - y), dst.width() as f64, dst.height() as f64);
            Some((crop, dst))
        }
        DWPOS_SPAN => {
            let (bw, bh) = (span.width() as f64, span.height() as f64);
            let s = (bw / iw).max(bh / ih);
            let (ox, oy) = ((iw - bw / s) / 2.0, (ih - bh / s) / 2.0);
            let crop = (ox + (mon.left - span.left) as f64 / s, oy + (mon.top - span.top) as f64 / s, mw / s, mh / s);
            Some((crop, full))
        }
        _ => {
            // fill (default)
            let s = (mw / iw).max(mh / ih);
            let (cw, ch) = (mw / s, mh / s);
            Some((((iw - cw) / 2.0, (ih - ch) / 2.0, cw, ch), full))
        }
    }
}

impl Wallpaper {
    pub(crate) fn refresh(&mut self) -> Result<()> {
        if self.checked.is_some_and(|t| t.elapsed() < RECHECK) && self.key.is_some() {
            return Ok(());
        }
        self.checked = Some(Instant::now());
        let key = read_key()?;
        if self.key.as_ref() == Some(&key) {
            return Ok(());
        }
        let c = key.bg; // COLORREF 0x00BBGGRR
        self.bg = [(c >> 16) as u8, (c >> 8) as u8, c as u8, 255];
        let span = key.mons.iter().fold(Rect::default(), |a, m| a.union(&m.0));
        self.rendered.clear();
        for (mon, path, mt) in &key.mons {
            let mut buf = vec![0u8; mon.area() as usize * 4];
            crate::pixels::fill(&mut buf, self.bg);
            if !path.is_empty() {
                let fresh = self.decoded.get(path).is_some_and(|d| d.0 == *mt);
                if !fresh
                    && let Ok((w, h, px)) = decode(path) {
                        self.decoded.insert(path.clone(), (*mt, w, h, px));
                    }
                if let Some((_, iw, ih, px)) = self.decoded.get(path) {
                    render_into(&mut buf, *mon, px, *iw, *ih, key.pos, span);
                }
            }
            self.rendered.push((*mon, buf));
        }
        self.decoded.retain(|p, _| key.mons.iter().any(|m| &m.1 == p));
        self.key = Some(key);
        Ok(())
    }

    /// Paint the desktop background into `region` of `dst` (covering `dst_rect`).
    pub fn paint(&mut self, dst: &mut [u8], dst_rect: Rect, region: &Region) -> Result<()> {
        self.refresh()?;
        let stride = dst_rect.width() as usize * 4;
        for r in &region.rects {
            for y in r.top..r.bottom {
                let o = (y - dst_rect.top) as usize * stride + (r.left - dst_rect.left) as usize * 4;
                crate::pixels::fill(&mut dst[o..o + r.width() as usize * 4], self.bg);
            }
            for (mon, px) in &self.rendered {
                let i = r.intersect(mon);
                if i.is_empty() {
                    continue;
                }
                let ms = mon.width() as usize * 4;
                let n = i.width() as usize * 4;
                for y in i.top..i.bottom {
                    let o = (y - dst_rect.top) as usize * stride + (i.left - dst_rect.left) as usize * 4;
                    let s = (y - mon.top) as usize * ms + (i.left - mon.left) as usize * 4;
                    dst[o..o + n].copy_from_slice(&px[s..s + n]);
                }
            }
        }
        Ok(())
    }
}

fn render_into(buf: &mut [u8], mon: Rect, px: &[u8], iw: u32, ih: u32, pos: i32, span: Rect) {
    let mw = mon.width() as usize;
    match placement(pos, iw as f64, ih as f64, mon, span) {
        None => {
            for y in 0..mon.height() as usize {
                for x in 0..mw {
                    let s = ((y % ih as usize) * iw as usize + x % iw as usize) * 4;
                    buf[(y * mw + x) * 4..(y * mw + x) * 4 + 4].copy_from_slice(&px[s..s + 4]);
                }
            }
        }
        Some((crop, dst)) => {
            if dst.is_empty() {
                return;
            }
            let Ok(img) = crate::image::resize(px, iw, ih, dst.width() as u32, dst.height() as u32, Some(crop)) else {
                return;
            };
            let n = dst.width() as usize * 4;
            for y in 0..dst.height() as usize {
                let o = ((dst.top as usize + y) * mw + dst.left as usize) * 4;
                buf[o..o + n].copy_from_slice(&img[y * n..(y + 1) * n]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn placements() {
        let mon = Rect::new(0, 0, 1920, 1080);
        // fill: 4:3 image on 16:9 crops top/bottom
        let (c, d) = placement(DWPOS_FILL.0, 1600.0, 1200.0, mon, mon).unwrap();
        assert_eq!(d, Rect::new(0, 0, 1920, 1080));
        assert!((c.2 - 1600.0).abs() < 1e-6 && (c.3 - 900.0).abs() < 1e-6 && (c.1 - 150.0).abs() < 1e-6);
        // fit: letterbox left/right
        let (_, d) = placement(DWPOS_FIT.0, 1600.0, 1200.0, mon, mon).unwrap();
        assert_eq!(d, Rect::new(240, 0, 1680, 1080));
        // center: small image centred unscaled
        let (c, d) = placement(DWPOS_CENTER.0, 100.0, 50.0, mon, mon).unwrap();
        assert_eq!(d, Rect::new(910, 515, 1010, 565));
        assert_eq!(c, (0.0, 0.0, 100.0, 50.0));
        assert!(placement(DWPOS_TILE.0, 10.0, 10.0, mon, mon).is_none());
    }
}
