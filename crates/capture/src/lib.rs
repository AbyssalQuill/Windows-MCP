//! Fast screen capture. CONTRACT FILE: keep these public signatures (the
//! server is written against them); add private modules freely.
//!
//! Backends: persistent DXGI Desktop Duplication per output (primary),
//! GDI BitBlt fallback (VM/RDP/empty frames, marked degraded for the process),
//! Windows.Graphics.Capture / PrintWindow for single windows.
//! Our overlay windows use WDA_EXCLUDEFROMCAPTURE and never appear.

mod compose;
mod d3d;
mod dda;
mod draw;
mod gdi;
mod image;
mod pixels;
mod region;
mod wallpaper;
mod wgc;

pub use draw::id_color;

use std::time::Instant;

use parking_lot::Mutex;
use wm_core::{Point, Rect};

/// Initialise COM (MTA) once per calling thread; harmless if the thread
/// already has an apartment.
pub(crate) fn com_init() {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    DONE.with(|d| {
        if !d.get() {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            d.set(true);
        }
    });
}

/// BGRA8 pixels (premultiplied not required; alpha = 255 for screen pixels).
#[derive(Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    /// width*height*4 bytes, rows top-down, stride = width*4.
    pub bgra: Vec<u8>,
    /// Virtual-desktop coordinate of pixel (0,0).
    pub origin: Point,
    /// "dxgi" | "gdi" | "wgc" | "printwindow" | "dxgi+compose" ...
    pub backend: String,
}

/// Which windows to make invisible in a capture (silently, nothing moves on
/// screen): their area is repainted from whatever is behind them.
#[derive(Clone, Debug, Default)]
pub struct HideSpec {
    /// Process base names, case-insensitive, ".exe" optional (e.g. "claude").
    pub processes: Vec<String>,
    pub hwnds: Vec<isize>,
}

#[derive(Clone, Debug, Default)]
pub struct CaptureInfo {
    /// Rects (virtual-desktop) that were repainted because of HideSpec.
    pub hidden: Vec<Rect>,
    /// Milliseconds spent: capture, compose.
    pub capture_ms: f64,
    pub compose_ms: f64,
}

pub struct Capturer {
    inner: Mutex<Inner>,
}

struct Inner {
    dda: dda::Dda,
    wgc: Option<wgc::Wgc>,
    wgc_retry: Option<Instant>,
    wgc_err: String,
    wall: wallpaper::Wallpaper,
    /// Progman WGC capture proved unusable (falls back to IDesktopWallpaper).
    desktop_wgc_bad: bool,
    /// WINMCP_CAPTURE_NO_WGC=1: force the PrintWindow paths (diagnostics).
    no_wgc: bool,
    last_backend: &'static str,
}

const WGC_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

impl Inner {
    fn wgc(&mut self) -> Option<&mut wgc::Wgc> {
        if self.no_wgc {
            return None;
        }
        if self.wgc.is_none() && self.wgc_retry.is_none_or(|t| Instant::now() >= t) {
            match wgc::Wgc::new(dda::primary_adapter().as_ref()) {
                Ok(w) => self.wgc = Some(w),
                Err(e) => {
                    self.wgc_err = e.to_string();
                    self.wgc_retry = Some(Instant::now() + WGC_RETRY);
                }
            }
        }
        self.wgc.as_mut()
    }

    /// Plain screen pixels of `rect` (opaque BGRA): DDA, else GDI BitBlt.
    fn screen(&mut self, rect: Rect) -> anyhow::Result<(Vec<u8>, &'static str)> {
        let mut buf = vec![0u8; rect.area() as usize * 4];
        if self.dda.degraded.is_none() && self.dda.capture_into(rect, &mut buf).is_ok() {
            if !self.dda.covers(&rect) {
                pixels::force_opaque(&mut buf); // off-monitor parts: opaque black
            }
            self.last_backend = "dxgi";
            return Ok((buf, "dxgi"));
        }
        gdi::screen(rect, &mut buf)?;
        self.last_backend = "gdi";
        Ok((buf, "gdi"))
    }

    /// One window's pixels inside `clip`: WGC (warm session) else PrintWindow.
    fn window_image(&mut self, w: &compose::Win, clip: Rect) -> anyhow::Result<(wgc::WinImage, &'static str)> {
        if let Some(g) = self.wgc()
            && let Ok(img) = g.grab(w.h, clip) {
                return Ok((img, "wgc"));
            }
        Ok((print_image(w, clip)?, "printwindow"))
    }

    /// Repaint `plan.region` of `buf` (covering `rect`) from the desktop and
    /// the kept windows behind/around the hidden ones.
    fn repaint(&mut self, buf: &mut [u8], rect: Rect, plan: &compose::Plan, desktop: Option<isize>) -> String {
        let region = &plan.region;
        // start every needed WGC session first so cold sessions warm up in parallel
        let use_desktop = desktop.filter(|_| !self.desktop_wgc_bad);
        if let Some(g) = self.wgc() {
            if let Some(d) = use_desktop {
                let _ = g.start(d);
            }
            for (w, _) in &plan.paint {
                let _ = g.start(w.h);
            }
        }
        let mut bg = "wallpaper";
        let mut painted = false;
        if let Some(d) = use_desktop
            && let Some(g) = self.wgc() {
                match g.grab(d, region.bbox()) {
                    Ok(img) if !pixels::alpha_all_zero(&img.bgra) => {
                        blit(buf, rect, &img, region, false);
                        painted = true;
                        bg = "desktop";
                    }
                    _ => self.desktop_wgc_bad = true,
                }
            }
        if !painted && self.wall.paint(buf, rect, region).is_err() {
            for r in &region.rects {
                fill_rect(buf, rect, *r, [0, 0, 0, 255]);
            }
            bg = "black";
        }
        let (mut n_wgc, mut n_pw, mut n_fail) = (0, 0, 0);
        for (w, clip) in &plan.paint {
            match self.window_image(w, clip.bbox()) {
                Ok((img, kind)) => {
                    blit(buf, rect, &img, clip, true);
                    if kind == "wgc" { n_wgc += 1 } else { n_pw += 1 }
                }
                Err(_) => n_fail += 1,
            }
        }
        let mut s = bg.to_string();
        if n_wgc > 0 {
            s += &format!(" wgc×{n_wgc}");
        }
        if n_pw > 0 {
            s += &format!(" printwindow×{n_pw}");
        }
        if n_fail > 0 {
            s += &format!(" failed×{n_fail}");
        }
        s
    }
}

/// PrintWindow(PW_RENDERFULLCONTENT) cropped to the frame, opaque with
/// Win11 rounded corners cut out (GDI leaves alpha undefined).
fn print_image(w: &compose::Win, clip: Rect) -> anyhow::Result<wgc::WinImage> {
    let (px, wr) = gdi::print_window(w.h)?;
    let f = w.frame.intersect(&wr);
    if f.is_empty() {
        anyhow::bail!("PrintWindow: empty frame");
    }
    let mut img = crop(&px, wr, f);
    pixels::force_opaque(&mut img);
    if !w.maximized {
        pixels::round_corners(&mut img, f.width() as usize, f.height() as usize, w.corner.max(0) as usize);
    }
    let want = f.intersect(&clip);
    if want.is_empty() {
        anyhow::bail!("PrintWindow: outside clip");
    }
    Ok(wgc::WinImage { bgra: crop(&img, f, want), rect: want })
}

/// Copy sub-rect `want` out of a `src_rect`-sized BGRA buffer.
fn crop(src: &[u8], src_rect: Rect, want: Rect) -> Vec<u8> {
    let (sw, n) = (src_rect.width() as usize * 4, want.width() as usize * 4);
    let mut out = Vec::with_capacity(n * want.height() as usize);
    for y in want.top..want.bottom {
        let o = (y - src_rect.top) as usize * sw + (want.left - src_rect.left) as usize * 4;
        out.extend_from_slice(&src[o..o + n]);
    }
    out
}

fn fill_rect(buf: &mut [u8], rect: Rect, r: Rect, px: [u8; 4]) {
    let r = r.intersect(&rect);
    let stride = rect.width() as usize * 4;
    for y in r.top..r.bottom {
        let o = (y - rect.top) as usize * stride + (r.left - rect.left) as usize * 4;
        pixels::fill(&mut buf[o..o + r.width() as usize * 4], px);
    }
}

/// Put `img` into `buf` (covering `rect`) restricted to `clip`; `blend` =
/// premultiplied src-over (rounded corners), else opaque copy.
fn blit(buf: &mut [u8], rect: Rect, img: &wgc::WinImage, clip: &region::Region, blend: bool) {
    let stride = rect.width() as usize * 4;
    let istride = img.rect.width() as usize * 4;
    for c in &clip.rects {
        let r = c.intersect(&img.rect).intersect(&rect);
        if r.is_empty() {
            continue;
        }
        let n = r.width() as usize * 4;
        for y in r.top..r.bottom {
            let d = (y - rect.top) as usize * stride + (r.left - rect.left) as usize * 4;
            let s = (y - img.rect.top) as usize * istride + (r.left - img.rect.left) as usize * 4;
            if blend {
                pixels::blend_over(&mut buf[d..d + n], &img.bgra[s..s + n]);
            } else {
                pixels::copy_opaque(&mut buf[d..d + n], &img.bgra[s..s + n]);
            }
        }
    }
}

fn monitor_rects() -> Vec<Rect> {
    wm_core::win::monitors().into_iter().map(|m| m.rect).collect()
}

impl Capturer {
    /// Cheap; heavy init (D3D devices, duplications) happens lazily on first
    /// capture and is kept warm afterwards. Thread-safe (&self everywhere).
    pub fn new() -> Self {
        Capturer {
            inner: Mutex::new(Inner {
                dda: dda::Dda::default(),
                wgc: None,
                wgc_retry: None,
                wgc_err: String::new(),
                wall: wallpaper::Wallpaper::default(),
                desktop_wgc_bad: wm_core::util::env_bool("WINMCP_CAPTURE_WALLPAPER_ONLY", false),
                no_wgc: wm_core::util::env_bool("WINMCP_CAPTURE_NO_WGC", false),
                last_backend: "dxgi",
            }),
        }
    }

    /// Optional: create DXGI duplications now (call from a background thread at startup).
    pub fn warm_up(&self) {
        com_init();
        let mut g = self.inner.lock();
        let _ = g.dda.warm_up();
        let _ = g.wgc();
        let _ = g.wall.refresh();
    }

    /// Capture `rect` (virtual-desktop coords; may span monitors; parts outside
    /// every monitor are black). `hide` = windows to remove silently.
    pub fn capture(&self, rect: Rect, hide: &HideSpec) -> anyhow::Result<(Frame, CaptureInfo)> {
        if rect.is_empty() {
            anyhow::bail!("empty capture rect {rect}");
        }
        com_init();
        let mut g = self.inner.lock();
        let t = wm_core::Stopwatch::start();
        let (mut buf, be) = g.screen(rect)?;
        let mut info = CaptureInfo { capture_ms: t.ms(), ..Default::default() };
        let mut backend = be.to_string();
        if !hide.processes.is_empty() || !hide.hwnds.is_empty() {
            let t = wm_core::Stopwatch::start();
            let (stack, desktop) = compose::stack(hide);
            if stack.iter().any(|w| w.hidden) {
                let plan = compose::plan(&stack, rect, &monitor_rects());
                if !plan.region.is_empty() {
                    let how = g.repaint(&mut buf, rect, &plan, desktop);
                    backend = format!("{be}+compose ({how})");
                    info.hidden = plan.region.rects.clone();
                }
            }
            info.compose_ms = t.ms();
        }
        let frame = Frame { width: rect.width() as u32, height: rect.height() as u32, bgra: buf, origin: Point::new(rect.left, rect.top), backend };
        Ok((frame, info))
    }

    /// Capture one top-level window's visible frame (DWM extended frame bounds),
    /// even when it is covered by other windows. Minimized windows -> error
    /// "window is minimized". Uses DDA crop when nothing covers it, otherwise
    /// WGC (CreateForWindow, no yellow border, no cursor), otherwise PrintWindow
    /// (PW_RENDERFULLCONTENT).
    pub fn capture_window(&self, hwnd: isize) -> anyhow::Result<(Frame, CaptureInfo)> {
        use wm_core::win;
        if !win::is_window(hwnd) {
            anyhow::bail!("window not found");
        }
        if win::window_state(hwnd) == wm_core::WinState::Minimized {
            anyhow::bail!("window is minimized");
        }
        com_init();
        let t = wm_core::Stopwatch::start();
        let frame = win::frame_rect(hwnd);
        if frame.is_empty() {
            anyhow::bail!("window has an empty frame");
        }
        let (stack, _) = compose::stack(&HideSpec::default());
        let mut off = region::Region::from_rect(frame);
        for m in monitor_rects() {
            off.subtract(&m);
        }
        let mut g = self.inner.lock();
        let mk = |bgra: Vec<u8>, r: Rect, backend: &str, ms: f64| {
            let f = Frame { width: r.width() as u32, height: r.height() as u32, bgra, origin: Point::new(r.left, r.top), backend: backend.into() };
            (f, CaptureInfo { capture_ms: ms, ..Default::default() })
        };
        if off.is_empty() && !win::is_cloaked(hwnd) && !compose::occluded(&stack, hwnd, &frame) {
            let (buf, be) = g.screen(frame)?;
            return Ok(mk(buf, frame, be, t.ms()));
        }
        let w = stack.iter().find(|w| w.h == hwnd).cloned().unwrap_or_else(|| {
            let maximized = win::window_state(hwnd) == wm_core::WinState::Maximized;
            compose::Win { h: hwnd, frame, outer: frame, hidden: false, opaque: true, corner: if maximized { 0 } else { 10 }, maximized }
        });
        let clip = Rect::new(i32::MIN / 2, i32::MIN / 2, i32::MAX / 2, i32::MAX / 2);
        let (mut img, kind) = g.window_image(&w, clip)?;
        pixels::force_opaque(&mut img.bgra); // premultiplied over black
        Ok(mk(img.bgra, img.rect, kind, t.ms()))
    }

    /// Name of the screen backend in use: "dxgi", or "gdi" when DDA is
    /// unavailable / degraded for this process (with the reason).
    pub fn backend_name(&self) -> String {
        let g = self.inner.lock();
        match &g.dda.degraded {
            Some(why) => format!("gdi (dxgi degraded: {why})"),
            None => g.last_backend.to_string(),
        }
    }

    /// Diagnostics: WGC availability and warm session count.
    pub fn wgc_status(&self) -> String {
        let g = self.inner.lock();
        match &g.wgc {
            Some(w) => format!("wgc ok, {} warm session(s), borderless={}", w.session_count(), w.borderless),
            None if g.wgc_err.is_empty() => "wgc not initialised".into(),
            None => format!("wgc unavailable: {}", g.wgc_err),
        }
    }

    /// Drop every duplication and WGC session (e.g. after WM_DISPLAYCHANGE).
    pub fn reset(&self) {
        let mut g = self.inner.lock();
        g.dda.reset();
        g.wgc = None;
        g.wgc_retry = None;
    }
}

impl Default for Capturer {
    fn default() -> Self {
        Self::new()
    }
}

/// Scale down to fit within max_w x max_h (aspect preserved) and by `scale`
/// (0.1..=1.0). Returns the frame unchanged (no copy) when no scaling is needed.
/// SIMD (fast_image_resize), Lanczos3 or CatmullRom.
pub fn fit(frame: Frame, max_w: u32, max_h: u32, scale: f64) -> Frame {
    image::fit(frame, max_w, max_h, scale)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    /// Fast PNG (fdeflate / Compression::Fast, adaptive filter). Default.
    Png,
    /// JPEG with quality 1..=100.
    Jpeg(u8),
}

impl ImageFormat {
    pub fn mime(&self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg(_) => "image/jpeg",
        }
    }
}

/// Encode BGRA frame. PNG drops alpha (RGB8). Target <= 15 ms for 1920x1080.
pub fn encode(frame: &Frame, fmt: ImageFormat) -> anyhow::Result<Vec<u8>> {
    image::encode(frame, fmt)
}

/// Annotation drawn in-place on a frame (coords are virtual-desktop; the
/// function maps them through frame.origin and `scale` = frame px per screen px).
#[derive(Clone, Debug, Default)]
pub struct Annotation {
    /// (screen rect, label id) boxes: 2 px outline, deterministic colour per id,
    /// small filled label with the id in white digits (embedded bitmap font).
    pub boxes: Vec<(Rect, u32)>,
    /// Draw cursor marker (red ring r=15, crosshair).
    pub cursor: Option<Point>,
    /// Grid columns/rows (light grey 1 px lines).
    pub grid: Option<(u32, u32)>,
}

pub fn annotate(frame: &mut Frame, ann: &Annotation, scale: f64) {
    draw::annotate(frame, ann, scale)
}
