//! Windows.Graphics.Capture per-window capture with a warm session cache.
//!
//! A session per HWND stays alive for `TTL` after its last use. Its
//! FrameArrived handler (free-threaded pool) always keeps only the newest
//! frame, so a warm capture is one GPU copy + map of the needed sub-rect.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::{Condvar, Mutex};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};
use wm_core::{Point, Rect};

use crate::d3d::{Device, tex_size};

pub const TTL: Duration = Duration::from_secs(30);
const MAX_SESSIONS: usize = 12;
const FIRST_FRAME: Duration = Duration::from_millis(300);
const FMT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

/// Premultiplied BGRA pixels covering `rect` (virtual-desktop coords).
pub struct WinImage {
    pub rect: Rect,
    pub bgra: Vec<u8>,
}

#[derive(Default)]
struct Shared {
    frame: Option<Direct3D11CaptureFrame>,
    seq: u64,
    size: SizeInt32,
}

type Sh = Arc<(Mutex<Shared>, Condvar)>;

struct Sess {
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    sh: Sh,
    used: Instant,
    keep: bool,
}

impl Drop for Sess {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(f) = self.sh.0.lock().frame.take() {
            let _ = f.Close();
        }
    }
}

struct SendDev(IDirect3DDevice);
unsafe impl Send for SendDev {}
unsafe impl Sync for SendDev {}

pub struct Wgc {
    dev: Device,
    rt: Arc<SendDev>,
    interop: IGraphicsCaptureItemInterop,
    sessions: HashMap<isize, Sess>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    pub borderless: bool,
}

unsafe impl Send for Wgc {}

impl Wgc {
    pub fn new(adapter: Option<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>) -> Result<Self> {
        crate::com_init();
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            bail!("Windows.Graphics.Capture not supported");
        }
        let dev = Device::new(adapter, true).or_else(|_| Device::new(None, true))?;
        let dxgi: IDXGIDevice = dev.dev.cast()?;
        let rt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // Ask once for borderless capture (unpackaged apps are normally allowed).
        let borderless = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
            .and_then(|op| op.join())
            .map(|s| s == windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus::Allowed)
            .unwrap_or(false);
        Ok(Wgc { dev, rt: Arc::new(SendDev(rt)), interop, sessions: HashMap::new(), staging: None, borderless })
    }

    /// Start (or keep) a session for `h` without waiting for its first frame.
    pub fn start(&mut self, h: isize) -> Result<()> {
        if let Some(s) = self.sessions.get_mut(&h) {
            s.used = Instant::now();
            return Ok(());
        }
        self.prune();
        if self.sessions.len() >= MAX_SESSIONS
            && let Some((&old, _)) = self.sessions.iter().min_by_key(|(_, s)| s.used) {
                self.sessions.remove(&old);
            }
        crate::com_init();
        let item: GraphicsCaptureItem =
            unsafe { self.interop.CreateForWindow(wm_core::win::hwnd(h)) }.context("WGC CreateForWindow")?;
        let size = item.Size()?;
        if size.Width <= 0 || size.Height <= 0 {
            bail!("WGC item has empty size");
        }
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.rt.0, FMT, 2, size)?;
        let sh: Sh = Arc::new((Mutex::new(Shared { size, ..Default::default() }), Condvar::new()));
        let (sh2, rt2) = (sh.clone(), self.rt.clone());
        pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |p, _| {
            let Some(p) = p.as_ref() else { return Ok(()) };
            let mut newest: Option<Direct3D11CaptureFrame> = None;
            while let Ok(f) = p.TryGetNextFrame() {
                if let Some(o) = newest.replace(f) {
                    let _ = o.Close();
                }
            }
            if let Some(f) = newest {
                let cs = f.ContentSize()?;
                let (m, cv) = &*sh2;
                let mut g = m.lock();
                if (cs.Width, cs.Height) != (g.size.Width, g.size.Height) && cs.Width > 0 && cs.Height > 0 {
                    let _ = p.Recreate(&rt2.0, FMT, 2, cs);
                    g.size = cs;
                }
                if let Some(o) = g.frame.replace(f) {
                    let _ = o.Close();
                }
                g.seq += 1;
                cv.notify_all();
            }
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        let keep = session.SetIsBorderRequired(false).is_ok();
        session.StartCapture()?;
        self.sessions.insert(h, Sess { _item: item, pool, session, sh, used: Instant::now(), keep });
        Ok(())
    }

    /// Newest frame of window `h`, cropped to `clip` (virtual-desktop).
    pub fn grab(&mut self, h: isize, clip: Rect) -> Result<WinImage> {
        self.start(h)?;
        let r = self.grab_started(h, clip);
        let drop_it = r.is_err() || self.sessions.get(&h).is_some_and(|s| !s.keep);
        if drop_it {
            self.sessions.remove(&h);
        }
        r
    }

    fn grab_started(&mut self, h: isize, clip: Rect) -> Result<WinImage> {
        let sh = self.sessions.get(&h).context("no session")?.sh.clone();
        let (m, cv) = &*sh;
        let mut g = m.lock();
        let deadline = Instant::now() + FIRST_FRAME;
        loop {
            let ready = match &g.frame {
                None => false,
                Some(f) => {
                    // after a resize the held texture can be smaller than the content
                    let cs = f.ContentSize()?;
                    let (tw, th) = tex_size(&frame_tex(f)?);
                    cs.Width as u32 <= tw && cs.Height as u32 <= th
                }
            };
            if ready || cv.wait_until(&mut g, deadline).timed_out() {
                break;
            }
        }
        let f = g.frame.as_ref().context("WGC delivered no frame")?;
        let tex = frame_tex(f)?;
        let cs = f.ContentSize()?;
        let (tw, th) = tex_size(&tex);
        let (cw, ch) = ((cs.Width as u32).min(tw) as i32, (cs.Height as u32).min(th) as i32);
        let org = tex_origin(h, cw, ch);
        let full = Rect::from_xywh(org.x, org.y, cw, ch);
        let want = full.intersect(&clip);
        if want.is_empty() {
            bail!("window frame does not intersect the requested area");
        }
        let (w, hh) = (want.width() as u32, want.height() as u32);
        if !self.staging.as_ref().is_some_and(|(_, sw, sh)| *sw >= w && *sh >= hh) {
            let (sw, sh) = (w.max(self.staging.as_ref().map_or(0, |s| s.1)), hh.max(self.staging.as_ref().map_or(0, |s| s.2)));
            self.staging = Some((self.dev.texture(sw, sh, true)?, sw, sh));
        }
        let st = self.staging.as_ref().unwrap().0.clone();
        self.dev.copy_region(&st, &tex, (want.left - org.x) as u32, (want.top - org.y) as u32, w, hh);
        let mut out = vec![0u8; w as usize * hh as usize * 4];
        let row = w as usize * 4;
        self.dev.read(&st, w, hh, |y, s| out[y * row..(y + 1) * row].copy_from_slice(s))?;
        drop(g);
        Ok(WinImage { rect: want, bgra: out })
    }

    pub fn prune(&mut self) {
        let now = Instant::now();
        self.sessions.retain(|&h, s| now.duration_since(s.used) < TTL && wm_core::win::is_window(h));
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }
}

fn frame_tex(f: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = f.Surface()?.cast()?;
    Ok(unsafe { access.GetInterface::<ID3D11Texture2D>()? })
}

/// Virtual-desktop position of texture pixel (0,0) for a cw x ch window frame.
/// WGC window frames match the DWM extended frame bounds on Win10 1903+ and
/// Win11; older builds deliver the GetWindowRect area.
fn tex_origin(h: isize, cw: i32, ch: i32) -> Point {
    let fr = wm_core::win::frame_rect(h);
    let wr = wm_core::win::window_rect(h);
    if (wr.width(), wr.height()) == (cw, ch) && (fr.width(), fr.height()) != (cw, ch) {
        return Point::new(wr.left, wr.top);
    }
    // centre on the frame when sizes disagree (mid-resize): best effort
    Point::new(fr.left + (fr.width() - cw) / 2, fr.top + (fr.height() - ch) / 2)
}
