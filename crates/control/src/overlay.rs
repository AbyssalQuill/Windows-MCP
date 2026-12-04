//! Overlay thread (DESIGN.md §3): one thread owns every HWND. Border strips
//! per monitor, the white-gold AI arrow and a click-ripple window, all
//! WS_EX_LAYERED|TRANSPARENT|TOPMOST|TOOLWINDOW|NOACTIVATE with
//! WDA_EXCLUDEFROMCAPTURE. Windows are created hidden at start; showing is
//! ShowWindow only. While visible, frames are paced by DwmFlush; while
//! hidden the thread blocks in GetMessage.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, unbounded};
use parking_lot::{Condvar, Mutex};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};
use wm_core::geom::glide_ms;
use wm_core::{Monitor, Point, PointerEvent};

use crate::hooks::WM_WAKE;
use crate::render::{self, BorderArt, ComposeState, Glide, Mix, Sprite};
use crate::syscursor;
use crate::state::{MS, SEC, St, now_ns};

pub(crate) enum Cmd {
    State(St, u64),
    Pulse,
    Pointer(PointerEvent, Point, u64),
    Stop,
}

/// Overlay timings for benches and NOTES (ms).
#[derive(Clone, Debug, Default)]
pub struct OverlayStats {
    /// Frames rendered while visible.
    pub frames: u64,
    /// Per-frame CPU (compose + UpdateLayeredWindow + SetWindowPos), excluding the DwmFlush wait.
    pub frame_median_ms: f64,
    pub frame_p95_ms: f64,
    pub frame_max_ms: f64,
    /// Totals over all frames: border compose vs UpdateLayeredWindow of the strips.
    pub compose_total_ms: f64,
    pub upload_total_ms: f64,
    /// Average cost of one alpha-only UpdateLayeredWindow, one content push, and pixels per push.
    pub ulw_alpha_avg_ms: f64,
    pub ulw_push_avg_ms: f64,
    pub ulw_push_avg_px: u64,
    /// Command received -> all strips shown (last time).
    pub show_ms: f64,
    /// Build of all windows and bitmaps at start (ms).
    pub build_ms: f64,
    /// Affinity self-test duration and detail.
    pub selftest_ms: f64,
    pub affinity_detail: String,
    pub windows: usize,
}

pub(crate) struct OverlayHandle {
    tx: Sender<Cmd>,
    tid: AtomicU32,
    pub alive: AtomicBool,
    pub visible: AtomicBool,
    pub beat: AtomicU64,
    shown: Mutex<u64>,
    shown_cv: Condvar,
    affinity: Mutex<Option<bool>>,
    aff_cv: Condvar,
    pub arm: OnceLock<Box<dyn Fn(u64) + Send + Sync>>,
    stats: Mutex<(OverlayStats, VecDeque<f64>)>,
    hwnds: Mutex<Vec<isize>>,
    /// Number of the last pointer command sent, and of the last one the arrow has reached.
    sent: AtomicU64,
    arrived: Mutex<u64>,
    arrived_cv: Condvar,
}

impl OverlayHandle {
    pub fn start() -> Arc<OverlayHandle> {
        let (tx, rx) = unbounded();
        let h = Arc::new(OverlayHandle {
            tx,
            tid: AtomicU32::new(0),
            alive: AtomicBool::new(true),
            visible: AtomicBool::new(false),
            beat: AtomicU64::new(now_ns()),
            shown: Mutex::new(0),
            shown_cv: Condvar::new(),
            affinity: Mutex::new(None),
            aff_cv: Condvar::new(),
            arm: OnceLock::new(),
            stats: Mutex::new((OverlayStats::default(), VecDeque::with_capacity(512))),
            hwnds: Mutex::new(Vec::new()),
            sent: AtomicU64::new(0),
            arrived: Mutex::new(0),
            arrived_cv: Condvar::new(),
        });
        let h2 = h.clone();
        let spawned = std::thread::Builder::new().name("wm-control-overlay".into()).spawn(move || {
            let h3 = h2.clone();
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || run(h3, rx)));
            if r.is_err() {
                let mut g = h2.affinity.lock();
                if g.is_none() {
                    *g = Some(false);
                }
            }
            h2.alive.store(false, Release);
            h2.visible.store(false, Release);
            h2.shown_cv.notify_all();
            h2.arrived_cv.notify_all();
            h2.aff_cv.notify_all();
        });
        if spawned.is_err() {
            h.alive.store(false, Release);
        }
        h
    }

    pub fn send(&self, c: Cmd) {
        if self.tx.send(c).is_ok() {
            let tid = self.tid.load(Acquire);
            if tid != 0 {
                let _ = unsafe { PostThreadMessageW(tid, WM_WAKE, WPARAM(0), LPARAM(0)) };
            }
        }
    }

    /// Send a pointer event; the returned number can be passed to `wait_arrived`.
    pub fn send_pointer(&self, ev: PointerEvent, cursor: Point) -> u64 {
        let seq = self.sent.fetch_add(1, AcqRel) + 1;
        self.send(Cmd::Pointer(ev, cursor, seq));
        seq
    }

    /// True once the arrow has finished pointer command `seq` (or the overlay is gone).
    pub fn wait_arrived(&self, seq: u64, timeout: Duration) -> bool {
        let mut g = self.arrived.lock();
        if *g < seq && self.alive.load(Acquire) {
            let _ = self.arrived_cv.wait_for(&mut g, timeout);
        }
        *g >= seq || !self.alive.load(Acquire)
    }

    fn arrive(&self, seq: u64) {
        let mut g = self.arrived.lock();
        if seq > *g {
            *g = seq;
            self.arrived_cv.notify_all();
        }
    }

    /// Wait until the border for `generation` (or a newer one) is shown.
    pub fn wait_shown(&self, generation: u64, timeout: Duration) -> bool {
        let mut g = self.shown.lock();
        let end = std::time::Instant::now() + timeout;
        while *g < generation {
            if !self.alive.load(Acquire) || self.shown_cv.wait_until(&mut g, end).timed_out() {
                return *g >= generation;
            }
        }
        true
    }

    /// Thread alive and, while animating, a heartbeat within the last second.
    pub fn healthy(&self, now: u64) -> bool {
        self.alive.load(Acquire) && (!self.visible.load(Acquire) || now.saturating_sub(self.beat.load(Acquire)) < SEC)
    }

    pub fn affinity_ok(&self, timeout: Duration) -> bool {
        let mut g = self.affinity.lock();
        if g.is_none() && self.alive.load(Acquire) {
            let _ = self.aff_cv.wait_for(&mut g, timeout);
        }
        g.unwrap_or(false)
    }

    pub fn stats(&self) -> OverlayStats {
        let g = self.stats.lock();
        let mut s = g.0.clone();
        let mut v: Vec<f64> = g.1.iter().copied().collect();
        if !v.is_empty() {
            v.sort_by(|a, b| a.total_cmp(b));
            s.frame_median_ms = v[v.len() / 2];
            s.frame_p95_ms = v[(v.len() * 95 / 100).min(v.len() - 1)];
            s.frame_max_ms = *v.last().unwrap();
        }
        s
    }

    pub fn hwnds(&self) -> Vec<isize> {
        self.hwnds.lock().clone()
    }

    pub fn stop(&self) {
        self.send(Cmd::Stop);
    }
}

// ------------------------------------------------------------------ layered window

struct Layer {
    hwnd: HWND,
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
    x: i32,
    y: i32,
    shown: bool,
    sca: u8,
}

fn ex_style() -> WINDOW_EX_STYLE {
    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
}

impl Layer {
    fn new(hinst: HINSTANCE, x: i32, y: i32, w: i32, h: i32, exclude: bool) -> Option<Layer> {
        unsafe {
            let hwnd = CreateWindowExW(ex_style(), CLASS, w!("wm-control-overlay"), WS_POPUP, x, y, w, h, None, None, Some(hinst), None)
                .ok()?;
            if exclude {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                let _ = DestroyWindow(hwnd);
                return None;
            };
            let old = SelectObject(dc, bmp.into());
            Some(Layer { hwnd, dc, bmp, old, bits: bits as *mut u8, w, h, x, y, shown: false, sca: 255 })
        }
    }
    fn buf(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h * 4) as usize) }
    }
    fn blend(sca: u8) -> BLENDFUNCTION {
        BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: sca, AlphaFormat: AC_SRC_ALPHA as u8 }
    }
    /// Upload bitmap content (dirty rect only) with a constant alpha.
    fn push(&mut self, sca: u8, dirty: Option<render::Dirty>) {
        let size = SIZE { cx: self.w, cy: self.h };
        let src = POINT { x: 0, y: 0 };
        let bf = Self::blend(sca);
        let rc = dirty.map(|(x0, y0, x1, y1)| RECT { left: x0, top: y0, right: x1, bottom: y1 });
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: std::ptr::null(),
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &src,
            crKey: COLORREF(0),
            pblend: &bf,
            dwFlags: ULW_ALPHA,
            prcDirty: rc.as_ref().map_or(std::ptr::null(), |r| r as *const RECT),
        };
        let t0 = now_ns();
        unsafe {
            if !UpdateLayeredWindowIndirect(self.hwnd, &info).as_bool() && rc.is_some() {
                let info2 = UPDATELAYEREDWINDOWINFO { prcDirty: std::ptr::null(), ..info };
                let _ = UpdateLayeredWindowIndirect(self.hwnd, &info2);
            }
        }
        let px = rc.map_or(self.w * self.h, |r| (r.right - r.left) * (r.bottom - r.top)) as u64;
        ULW.with(|u| {
            let mut v = u.get();
            v[2] += 1;
            v[3] += now_ns() - t0;
            v[4] += px;
            u.set(v);
        });
        self.sca = sca;
    }
    /// Upload the whole bitmap and move the window in the same call, so a new frame never shows
    /// at the old position or the old frame at the new one.
    fn push_at(&mut self, sca: u8, x: i32, y: i32) {
        let size = SIZE { cx: self.w, cy: self.h };
        let src = POINT { x: 0, y: 0 };
        let dst = POINT { x, y };
        let bf = Self::blend(sca);
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: &dst,
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &src,
            crKey: COLORREF(0),
            pblend: &bf,
            dwFlags: ULW_ALPHA,
            prcDirty: std::ptr::null(),
        };
        let t0 = now_ns();
        unsafe {
            let _ = UpdateLayeredWindowIndirect(self.hwnd, &info);
        }
        ULW.with(|u| {
            let mut v = u.get();
            v[2] += 1;
            v[3] += now_ns() - t0;
            v[4] += (self.w * self.h) as u64;
            u.set(v);
        });
        self.sca = sca;
        self.x = x;
        self.y = y;
    }
    /// Constant-alpha change only: no bitmap upload.
    fn alpha(&mut self, sca: u8) {
        if sca == self.sca {
            return;
        }
        let bf = Self::blend(sca);
        let t0 = now_ns();
        unsafe {
            let _ = UpdateLayeredWindow(self.hwnd, None, None, None, None, None, COLORREF(0), Some(&bf), ULW_ALPHA);
        }
        ULW.with(|u| {
            let mut v = u.get();
            v[0] += 1;
            v[1] += now_ns() - t0;
            u.set(v);
        });
        self.sca = sca;
    }
    fn move_to(&mut self, x: i32, y: i32) {
        if (x, y) == (self.x, self.y) {
            return;
        }
        self.x = x;
        self.y = y;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW | SWP_NOOWNERZORDER,
            );
        }
    }
    fn show(&mut self) {
        if !self.shown {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            self.shown = true;
        }
    }
    fn hide(&mut self) {
        if self.shown {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.shown = false;
        }
    }
    fn topmost(&self) {
        if self.shown {
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Show + make topmost several layers in one DeferWindowPos transaction.
fn show_batch(layers: &mut [&mut Layer]) {
    let todo: Vec<usize> = (0..layers.len()).filter(|&i| !layers[i].shown).collect();
    if todo.is_empty() {
        return;
    }
    let ok = unsafe {
        BeginDeferWindowPos(todo.len() as i32).ok().and_then(|mut d| {
            for &i in &todo {
                d = DeferWindowPos(
                    d,
                    layers[i].hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )
                .ok()?;
            }
            EndDeferWindowPos(d).ok()
        })
    };
    for &i in &todo {
        if ok.is_some() {
            layers[i].shown = true;
        } else {
            layers[i].show();
        }
    }
}

const CLASS: PCWSTR = w!("WmControlOverlay");

/// WDA_EXCLUDEFROMCAPTURE on the visible overlay windows. Debug escape hatch
/// WMCP_OVERLAY_CAPTURABLE=1 leaves it off so a screen grab can show the
/// overlay (used only by examples/live_demo to inspect the real pixels).
fn exclude() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| !wm_core::util::env_bool("WMCP_OVERLAY_CAPTURABLE", false))
}

thread_local! {
    /// [alpha calls, alpha ns, content pushes, push ns, pushed pixels]
    static ULW: Cell<[u64; 5]> = const { Cell::new([0; 5]) };
    static REBUILD: Cell<bool> = const { Cell::new(false) };
    static REASSERT: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
            REBUILD.with(|r| r.set(true));
            unsafe { DefWindowProcW(h, msg, wp, lp) }
        }
        _ => unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
}

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    REASSERT.with(|r| r.set(true));
}

// ------------------------------------------------------------------ self-test

fn grab(x: i32, y: i32, w: i32, h: i32) -> Vec<[u8; 3]> {
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut out = Vec::new();
        if let Ok(bmp) = CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            let old = SelectObject(mem, bmp.into());
            let _ = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0));
            let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
            out = px.chunks(4).map(|p| [p[2], p[1], p[0]]).collect();
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
        }
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        out
    }
}

fn near(px: &[[u8; 3]], c: [u8; 3]) -> bool {
    !px.is_empty() && px.iter().all(|p| p.iter().zip(c).all(|(a, b)| (*a as i32 - b as i32).abs() <= 24))
}

/// Show a 4x4 opaque magenta window with WDA_EXCLUDEFROMCAPTURE in the
/// bottom-right corner of the primary monitor, BitBlt the screen there and
/// check it is not magenta. A second window without the affinity is the
/// positive control (proves the BitBlt sees layered windows at all).
fn self_test(hinst: HINSTANCE, mons: &[Monitor]) -> (bool, String) {
    let Some(m) = mons.iter().find(|m| m.primary).or(mons.first()) else {
        return (false, "no monitor".into());
    };
    let (x, y, n) = (m.rect.right - 5, m.rect.bottom - 5, 4);
    let base = grab(x, y, n, n);
    let flush = || unsafe {
        let _ = DwmFlush();
        let _ = DwmFlush();
    };
    let fill = |l: &mut Layer, c: [u8; 3]| {
        for p in l.buf().chunks_mut(4) {
            p.copy_from_slice(&[c[2], c[1], c[0], 255]);
        }
        l.push(255, None);
        l.show();
    };
    let magenta = [255, 0, 255];
    let Some(mut a) = Layer::new(hinst, x, y, n, n, true) else {
        return (false, "test window failed".into());
    };
    let mut aff = 0u32;
    let _ = unsafe { GetWindowDisplayAffinity(a.hwnd, &mut aff) };
    fill(&mut a, magenta);
    flush();
    let seen_a = grab(x, y, n, n);
    drop(a);
    let ctl = if base.first().map_or(0, |p| p[1]) > 128 { [0, 0, 160] } else { [0, 255, 0] };
    let mut seen_b = Vec::new();
    if let Some(mut b) = Layer::new(hinst, x, y, n, n, false) {
        fill(&mut b, ctl);
        flush();
        seen_b = grab(x, y, n, n);
    }
    let excluded = aff == WDA_EXCLUDEFROMCAPTURE.0 && !near(&seen_a, magenta);
    let control_ok = near(&seen_b, ctl);
    let detail = format!(
        "affinity=0x{aff:X} test_window_captured={} control_window_captured={control_ok}",
        near(&seen_a, magenta)
    );
    if control_ok {
        (excluded, detail)
    } else {
        // BitBlt cannot see layered windows here: fall back to the API answer.
        (aff == WDA_EXCLUDEFROMCAPTURE.0, detail + " (inconclusive capture; trusting GetWindowDisplayAffinity)")
    }
}

// ------------------------------------------------------------------ animation state

/// Linear value moving toward a target at a fixed rate (per ms).
#[derive(Clone, Copy)]
struct Anim {
    v: f64,
    target: f64,
    rate: f64,
}

impl Anim {
    fn step(&mut self, dt_ms: f64) {
        let d = self.target - self.v;
        let s = self.rate * dt_ms;
        self.v = if d.abs() <= s { self.target } else { self.v + s * d.signum() };
    }
    fn go(&mut self, target: f64, ms: f64) {
        self.target = target;
        self.rate = 1.0 / ms.max(1.0);
    }
    fn settled(&self) -> bool {
        self.v == self.target
    }
}

struct MonLayers {
    art: BorderArt,
    strips: Vec<(Layer, ComposeState)>,
    mon: Monitor,
}

struct Arrow {
    layer: Option<Layer>,
    sprite_scale: f64,
    hot: (i32, i32),
    in_lease: bool,
    pos: (f64, f64),
    /// The glide in flight and the pointer command it answers.
    glide: Option<(Glide, u64)>,
    /// A drag is in flight (the head stays pressed).
    dragging: bool,
    press_t: Option<u64>,
    alpha: Anim,
    /// Head rotation, and the pose of the bitmap on screen: angle, size, sub-pixel offset.
    tilt: render::Tilt,
    drawn: (f64, f64, (f64, f64)),
    /// When the arrow last came to rest (drives the idle nod).
    rest_since: u64,
}

struct Ripple {
    layer: Option<Layer>,
    scale: f64,
    starts: Vec<u64>,
}

struct Ov {
    h: Arc<OverlayHandle>,
    hinst: HINSTANCE,
    mons: Vec<MonLayers>,
    arrow: Arrow,
    ripple: Ripple,
    generation: u64,
    mode: St,
    visible: bool,
    vis: Anim,
    colour: Anim,
    pulse: Option<(u64, f64)>,
    show_t: u64,
    last_t: u64,
    last_border: u64,
    ws: Vec<u32>,
    t_compose: u64,
    t_upload: u64,
}

fn scale_at(mons: &[MonLayers], p: (f64, f64)) -> f64 {
    let pt = Point::new(p.0 as i32, p.1 as i32);
    mons.iter().find(|m| m.mon.rect.contains(pt)).or(mons.first()).map_or(1.0, |m| m.mon.scale)
}

impl Ov {
    fn build_border(&mut self) {
        self.mons.clear();
        for m in wm_core::win::monitors() {
            let (mw, mh) = (m.rect.width(), m.rect.height());
            if mw <= 0 || mh <= 0 {
                continue;
            }
            let art = BorderArt::new(mw, mh, m.scale);
            let mut strips = Vec::new();
            for s in &art.strips {
                if let Some(mut l) = Layer::new(self.hinst, m.rect.left + s.g.x, m.rect.top + s.g.y, s.g.w, s.g.h, exclude()) {
                    l.buf().copy_from_slice(&s.sets[0][0]);
                    l.push(0, None);
                    let mut st = ComposeState::default();
                    st.mark_base();
                    strips.push((l, st));
                }
            }
            self.mons.push(MonLayers { art, strips, mon: m });
        }
    }

    fn ensure_arrow(&mut self, scale: f64) {
        if self.arrow.layer.is_some() && (self.arrow.sprite_scale - scale).abs() < 1e-6 {
            return;
        }
        let sp: Sprite = render::arrow(scale);
        let (x, y) = (self.arrow.pos.0 as i32 - sp.hot.0, self.arrow.pos.1 as i32 - sp.hot.1);
        let was_shown = self.arrow.layer.as_ref().is_some_and(|l| l.shown);
        if let Some(mut l) = Layer::new(self.hinst, x, y, sp.w, sp.h, exclude()) {
            l.buf().copy_from_slice(&sp.px);
            l.push(0, None);
            if was_shown {
                l.show();
            }
            self.arrow.layer = Some(l);
            self.arrow.hot = sp.hot;
            self.arrow.sprite_scale = scale;
            self.arrow.drawn = (0.0, 1.0, (0.0, 0.0));
        }
    }

    fn ensure_ripple(&mut self, scale: f64) {
        if self.ripple.layer.is_some() && (self.ripple.scale - scale).abs() < 1e-6 {
            return;
        }
        let n = (64.0 * scale).round() as i32;
        if let Some(mut l) = Layer::new(self.hinst, -n * 2, -n * 2, n, n, exclude()) {
            l.push(0, None);
            self.ripple.layer = Some(l);
            self.ripple.scale = scale;
        }
    }

    fn publish_hwnds(&self) {
        let mut v: Vec<isize> = self.mons.iter().flat_map(|m| m.strips.iter().map(|(l, _)| l.hwnd.0 as isize)).collect();
        v.extend(self.arrow.layer.iter().map(|l| l.hwnd.0 as isize));
        v.extend(self.ripple.layer.iter().map(|l| l.hwnd.0 as isize));
        let n = v.len();
        *self.h.hwnds.lock() = v;
        self.h.stats.lock().0.windows = n;
    }

    fn reassert_topmost(&self) {
        for m in &self.mons {
            for (l, _) in &m.strips {
                l.topmost();
            }
        }
        if let Some(l) = &self.ripple.layer {
            l.topmost();
        }
        if let Some(l) = &self.arrow.layer {
            l.topmost();
        }
    }

    fn breath_sca(&self, now: u64) -> u8 {
        let t = now.saturating_sub(self.show_t) as f64 / 1e9;
        let p = self.pulse_now(now);
        let b = render::breath(t);
        (255.0 * render::smoothstep(self.vis.v) * (b + (1.0 - b) * p)).round().clamp(0.0, 255.0) as u8
    }

    fn pulse_now(&self, now: u64) -> f64 {
        self.pulse.map_or(0.0, |(t0, from)| render::pulse_level((now.saturating_sub(t0)) as f64 / 1e6, from))
    }

    fn mix(&self, now: u64) -> Mix {
        let t = now.saturating_sub(self.show_t) as f64 / 1e9;
        Mix {
            c: render::smoothstep(self.colour.v) as f32,
            p: self.pulse_now(now) as f32,
            sheen: ((t / render::SHEEN_LAP_S).fract()) as f32,
        }
    }

    fn render_border(&mut self, now: u64) {
        let m = self.mix(now);
        let sca = self.breath_sca(now);
        for ml in &mut self.mons {
            for ((l, st), art) in ml.strips.iter_mut().zip(&ml.art.strips) {
                let t0 = now_ns();
                let d = render::compose(art, l.buf(), &m, ml.art.perim, st, &mut self.ws);
                let t1 = now_ns();
                match d {
                    Some(d) => l.push(sca, Some(d)),
                    None => l.alpha(sca),
                }
                self.t_compose += t1 - t0;
                self.t_upload += now_ns() - t1;
            }
        }
    }

    fn show(&mut self, now: u64) {
        let t0 = now_ns();
        self.show_t = now;
        self.vis = Anim { v: 0.5, target: 1.0, rate: 1.0 / 100.0 };
        self.colour = Anim { v: 0.0, target: 0.0, rate: 1.0 / 120.0 };
        self.pulse = None;
        // Strip bitmaps already hold the base art (uploaded at build/hide):
        // showing is a constant-alpha update + SetWindowPos per strip.
        let sca = self.breath_sca(now);
        let mut layers: Vec<&mut Layer> = self.mons.iter_mut().flat_map(|m| m.strips.iter_mut().map(|(l, _)| l)).collect();
        for l in layers.iter_mut() {
            l.alpha(sca);
        }
        let t1 = now_ns();
        show_batch(&mut layers);
        if std::env::var_os("WMCP_DEBUG_SHOW").is_some() {
            eprintln!("show: alpha {:.2} ms, windows {:.2} ms", (t1 - t0) as f64 / 1e6, (now_ns() - t1) as f64 / 1e6);
        }
        self.visible = true;
        self.h.visible.store(true, Release);
        self.last_t = now;
        self.last_border = 0;
        self.h.stats.lock().0.show_ms = (now_ns() - t0) as f64 / 1e6;
    }

    fn hide_all(&mut self) {
        for ml in &mut self.mons {
            for (l, _) in &mut ml.strips {
                l.hide();
            }
        }
        if let Some(l) = &mut self.arrow.layer {
            l.hide();
        }
        if let Some(l) = &mut self.ripple.layer {
            l.hide();
        }
        self.ripple.starts.clear();
        // Restore the base art while idle so the next show needs no upload.
        for ml in &mut self.mons {
            for ((l, st), art) in ml.strips.iter_mut().zip(&ml.art.strips) {
                if !st.is_base() {
                    l.buf().copy_from_slice(&art.sets[0][0]);
                    l.push(0, None);
                    st.mark_base();
                }
            }
        }
        self.arrow.in_lease = false;
        self.drop_motion();
        self.arrow.tilt = render::Tilt::default();
        syscursor::restore();
        self.visible = false;
        self.h.visible.store(false, Release);
    }

    fn ack(&self, generation: u64) {
        {
            let mut g = self.h.shown.lock();
            *g = (*g).max(generation);
        }
        self.h.shown_cv.notify_all();
        if let Some(arm) = self.h.arm.get() {
            arm(generation);
        }
    }

    fn on_cmd(&mut self, c: Cmd) -> bool {
        let now = now_ns();
        match c {
            Cmd::Stop => return false,
            Cmd::State(st, generation) => {
                if generation < self.generation {
                    return true;
                }
                self.generation = generation;
                self.mode = st;
                match st {
                    St::Ai => {
                        if !self.visible {
                            self.show(now);
                        } else {
                            self.vis.go(1.0, 100.0);
                            self.colour.go(0.0, 120.0);
                            if self.arrow.in_lease {
                                self.arrow.alpha.go(1.0, 90.0);
                                if let Some(l) = &mut self.arrow.layer {
                                    l.show();
                                }
                                syscursor::hide();
                            }
                        }
                        self.ack(generation);
                    }
                    // The user is taking over or the lease ended: their pointer comes back at
                    // once, while the AI arrow fades out.
                    St::Pending => {
                        self.colour.go(1.0, 120.0);
                        self.arrow.alpha.go(0.0, 120.0);
                        syscursor::restore();
                    }
                    _ => {
                        self.vis.go(0.0, 180.0);
                        self.arrow.alpha.go(0.0, 180.0);
                        self.drop_motion();
                        syscursor::restore();
                    }
                }
            }
            Cmd::Pulse => {
                if self.visible && matches!(self.mode, St::Ai | St::Pending) {
                    let lvl = self.pulse_now(now);
                    self.pulse = Some((now, lvl));
                }
            }
            Cmd::Pointer(ev, cursor, seq) => {
                if !self.visible || self.mode != St::Ai {
                    self.h.arrive(seq);
                    return true;
                }
                if !self.arrow.in_lease {
                    self.arrow.in_lease = true;
                    self.arrow.pos = (cursor.x as f64, cursor.y as f64);
                    self.arrow.glide = None;
                    let sc = scale_at(&self.mons, self.arrow.pos);
                    self.ensure_arrow(sc);
                    self.arrow.alpha = Anim { v: 0.0, target: 1.0, rate: 1.0 / 90.0 };
                    let (hx, hy) = self.arrow.hot;
                    let (px, py) = (self.arrow.pos.0 as i32 - hx, self.arrow.pos.1 as i32 - hy);
                    if let Some(l) = &mut self.arrow.layer {
                        l.alpha(0);
                        l.move_to(px, py);
                        l.show();
                    }
                    self.arrow.rest_since = now;
                    self.reassert_topmost();
                    // From here on the arrow stands in for the system pointer.
                    syscursor::hide();
                }
                let pt = |p: Point| (p.x as f64, p.y as f64);
                match ev {
                    PointerEvent::Move(p) => self.target(pt(p), None, seq, now),
                    PointerEvent::Click { p, count, .. } => {
                        // `approach` has brought the arrow here; this is the press itself.
                        self.drop_motion();
                        self.arrow.pos = pt(p);
                        self.arrow.rest_since = now;
                        self.arrow.press_t = Some(now);
                        self.start_ripple(pt(p), count.clamp(1, 3), now);
                        self.h.arrive(seq);
                    }
                    PointerEvent::Drag { from, to, ms } => {
                        self.arrow.pos = pt(from);
                        self.target(pt(to), Some(ms), seq, now);
                    }
                }
            }
        }
        true
    }

    /// Start a straight glide to `p`; `drag_ms` gives the exact duration of a held drag.
    fn target(&mut self, p: (f64, f64), drag_ms: Option<u64>, seq: u64, now: u64) {
        let a = &mut self.arrow;
        let dist = (p.0 - a.pos.0).hypot(p.1 - a.pos.1);
        if dist < 1.5 || render::cursor_speed() == render::CursorSpeed::Instant {
            a.glide = None;
            a.dragging = false;
            a.pos = p;
            a.rest_since = now;
            self.h.arrive(seq);
            return;
        }
        a.dragging = drag_ms.is_some();
        let glide = match drag_ms {
            // A held drag turns only slightly: the hand is busy pulling.
            Some(ms) => Glide::new(a.pos, p, ms as f64, 0.3, now),
            None => Glide::new(a.pos, p, glide_ms(dist), 1.0, now),
        };
        a.glide = Some((glide, seq));
    }

    /// Forget the glide in flight and release anyone waiting for it.
    fn drop_motion(&mut self) {
        self.arrow.glide = None;
        self.arrow.dragging = false;
        self.arrow.press_t = None;
        self.h.arrive(self.h.sent.load(Acquire));
    }

    fn start_ripple(&mut self, p: (f64, f64), rings: u8, now: u64) {
        let sc = scale_at(&self.mons, p);
        self.ensure_ripple(sc);
        self.ripple.starts = (0..rings as u64).map(|i| now + i * 90 * MS).collect();
        if let Some(l) = &mut self.ripple.layer {
            let n = l.w;
            l.move_to(p.0 as i32 - n / 2, p.1 as i32 - n / 2);
        }
    }

    fn animating(&self) -> bool {
        self.visible
    }

    fn frame(&mut self, now: u64) {
        let dt = (now.saturating_sub(self.last_t)) as f64 / 1e6;
        self.last_t = now;
        self.vis.step(dt);
        self.colour.step(dt);
        self.arrow.alpha.step(dt);
        if let Some((t0, _)) = self.pulse {
            if (now - t0) as f64 / 1e6 > render::pulse_total_ms() {
                self.pulse = None;
            }
        }
        // Border: capped at 60 fps even on high-refresh monitors.
        if now.saturating_sub(self.last_border) >= 15_500_000 || !self.vis.settled() || self.pulse.is_some() {
            self.last_border = now;
            self.render_border(now);
        }
        // Arrow glide.
        let mut arrived = None;
        let mut facing = None;
        if let Some((g, seq)) = self.arrow.glide {
            self.arrow.pos = g.pos(now);
            facing = Some(g.facing(now));
            if g.done(now) {
                self.arrow.glide = None;
                self.arrow.dragging = false;
                self.arrow.rest_since = now;
                arrived = Some(seq);
            }
        }
        let vis = render::smoothstep(self.vis.v);
        let a_sca = (255.0 * render::smoothstep(self.arrow.alpha.v) * vis).round() as u8;
        let (hx, hy) = self.arrow.hot;
        let pos = self.arrow.pos;
        let hide_arrow = self.arrow.alpha.settled() && self.arrow.alpha.v == 0.0;
        // Head: face the way it travels, then swing back; an idle nod at rest.
        let target = facing
            .unwrap_or_else(|| render::idle_tilt(now.saturating_sub(self.arrow.rest_since) as f64 / 1e9));
        self.arrow.tilt.step(target, dt);
        let mut size = if self.arrow.dragging { 0.9 } else { 1.0 };
        if let Some(t0) = self.arrow.press_t {
            let ms = now.saturating_sub(t0) as f64 / 1e6;
            if ms < render::PRESS_MS {
                size = render::press_size(ms);
            } else {
                self.arrow.press_t = None;
            }
        }
        let angle = self.arrow.tilt.angle;
        let scale = self.arrow.sprite_scale;
        let a = &mut self.arrow;
        if let Some(l) = &mut a.layer {
            if l.shown {
                // The window sits on whole pixels; the fraction goes into the bitmap, so slow
                // movement does not step.
                let (fx, fy) = (pos.0.floor(), pos.1.floor());
                let off = (pos.0 - fx, pos.1 - fy);
                let (x, y) = (fx as i32 - hx, fy as i32 - hy);
                let (da, ds, doff) = a.drawn;
                let changed = render::wrap_angle(angle - da).abs() > 0.005
                    || (size - ds).abs() > 0.004
                    || (off.0 - doff.0).abs() > 0.12
                    || (off.1 - doff.1).abs() > 0.12;
                if changed {
                    let sp = render::arrow_pose(scale, angle, size, (off.0 as f32, off.1 as f32));
                    l.buf().copy_from_slice(&sp.px);
                    l.push_at(a_sca, x, y);
                    a.drawn = (angle, size, off);
                } else {
                    l.move_to(x, y);
                    l.alpha(a_sca);
                }
                if hide_arrow {
                    l.hide();
                }
            }
        }
        // Report arrival only after the frame that shows the arrow on its target.
        if let Some(seq) = arrived {
            self.h.arrive(seq);
        }
        // Ripples.
        if !self.ripple.starts.is_empty() {
            let prog: Vec<f64> = self.ripple.starts.iter().map(|&s| (now as f64 - s as f64) / 220e6).collect();
            let scale = self.ripple.scale;
            if let Some(l) = &mut self.ripple.layer {
                if prog.iter().all(|&t| t >= 1.0) {
                    l.hide();
                    self.ripple.starts.clear();
                } else {
                    let n = l.w;
                    render::ripple(l.buf(), n, scale, &prog);
                    l.push((255.0 * vis).round() as u8, None);
                    l.show();
                }
            }
        }
        if self.mode != St::Ai && self.mode != St::Pending && self.vis.settled() && self.vis.v == 0.0 {
            self.hide_all();
        }
    }
}

fn run(h: Arc<OverlayHandle>, rx: Receiver<Cmd>) {
    let t_build = now_ns();
    h.tid.store(unsafe { GetCurrentThreadId() }, Release);
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }.map(|m| HINSTANCE(m.0)).unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wndproc),
        hInstance: hinst,
        lpszClassName: CLASS,
        ..Default::default()
    };
    unsafe { RegisterClassExW(&wc) };
    // Hidden top-level window: receives WM_DISPLAYCHANGE / WM_DPICHANGED / WM_SETTINGCHANGE.
    let sink = unsafe {
        CreateWindowExW(WS_EX_TOOLWINDOW, CLASS, w!("wm-control-overlay-sink"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst), None)
    }
    .ok();
    let hook = unsafe {
        SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, WINEVENT_OUTOFCONTEXT)
    };
    let mut ov = Ov {
        h: h.clone(),
        hinst,
        mons: Vec::new(),
        arrow: Arrow {
            layer: None,
            sprite_scale: 0.0,
            hot: (0, 0),
            in_lease: false,
            pos: (0.0, 0.0),
            glide: None,
            dragging: false,
            press_t: None,
            alpha: Anim { v: 0.0, target: 0.0, rate: 0.01 },
            tilt: render::Tilt::default(),
            drawn: (0.0, 1.0, (0.0, 0.0)),
            rest_since: 0,
        },
        ripple: Ripple { layer: None, scale: 0.0, starts: Vec::new() },
        generation: 0,
        mode: St::Ready,
        visible: false,
        vis: Anim { v: 0.0, target: 0.0, rate: 0.01 },
        colour: Anim { v: 0.0, target: 0.0, rate: 0.01 },
        pulse: None,
        show_t: 0,
        last_t: 0,
        last_border: 0,
        ws: Vec::new(),
        t_compose: 0,
        t_upload: 0,
    };
    ov.build_border();
    let sc = ov.mons.iter().find(|m| m.mon.primary).or(ov.mons.first()).map_or(1.0, |m| m.mon.scale);
    ov.arrow.pos = (-1000.0, -1000.0);
    ov.ensure_arrow(sc);
    ov.ensure_ripple(sc);
    ov.publish_hwnds();
    let build_ms = (now_ns() - t_build) as f64 / 1e6;
    // Affinity self-test (needs a few DWM frames; commands queue meanwhile).
    let t_test = now_ns();
    let mons: Vec<Monitor> = ov.mons.iter().map(|m| m.mon.clone()).collect();
    let (ok, detail) = self_test(hinst, &mons);
    {
        let mut s = h.stats.lock();
        s.0.build_ms = build_ms;
        s.0.selftest_ms = (now_ns() - t_test) as f64 / 1e6;
        s.0.affinity_detail = detail;
    }
    *h.affinity.lock() = Some(ok);
    h.aff_cv.notify_all();

    let mut msg = MSG::default();
    'main: loop {
        h.beat.store(now_ns(), Release);
        if ov.animating() {
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == WM_QUIT {
                    break 'main;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        } else {
            let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if r.0 <= 0 {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while let Ok(c) = rx.try_recv() {
            if !ov.on_cmd(c) {
                break 'main;
            }
        }
        if REBUILD.with(|r| r.replace(false)) {
            let cur: Vec<_> = ov.mons.iter().map(|m| (m.mon.rect, m.mon.dpi)).collect();
            let new: Vec<_> = wm_core::win::monitors().iter().map(|m| (m.rect, m.dpi)).collect();
            if cur != new {
                let was = ov.visible;
                ov.build_border();
                ov.publish_hwnds();
                if was {
                    let now = now_ns();
                    for ml in &mut ov.mons {
                        for (l, _) in &mut ml.strips {
                            l.show();
                        }
                    }
                    ov.render_border(now);
                }
            }
        }
        if REASSERT.with(|r| r.replace(false)) && ov.visible {
            ov.reassert_topmost();
        }
        if ov.animating() {
            let t = now_ns();
            ov.t_compose = 0;
            ov.t_upload = 0;
            ov.frame(t);
            let cpu = (now_ns() - t) as f64 / 1e6;
            {
                let mut s = h.stats.lock();
                s.0.frames += 1;
                if s.1.len() >= 512 {
                    s.1.pop_front();
                }
                s.1.push_back(cpu);
                s.0.compose_total_ms += ov.t_compose as f64 / 1e6;
                s.0.upload_total_ms += ov.t_upload as f64 / 1e6;
                let u = ULW.with(|u| u.get());
                s.0.ulw_alpha_avg_ms = u[1] as f64 / 1e6 / u[0].max(1) as f64;
                s.0.ulw_push_avg_ms = u[3] as f64 / 1e6 / u[2].max(1) as f64;
                s.0.ulw_push_avg_px = u[4] / u[2].max(1);
            }
            h.beat.store(now_ns(), Release);
            if ov.animating() {
                let f0 = now_ns();
                if unsafe { DwmFlush() }.is_err() || now_ns() - f0 < 2 * MS {
                    // No composition pacing available (or it returned at once): ~60 Hz timer.
                    let spent = now_ns() - t;
                    std::thread::sleep(Duration::from_nanos((16 * MS).saturating_sub(spent)));
                }
            }
        }
    }
    ov.hide_all();
    drop(ov);
    unsafe {
        if !hook.is_invalid() {
            let _ = UnhookWinEvent(hook);
        }
        if let Some(s) = sink {
            let _ = DestroyWindow(s);
        }
        let _ = UnregisterClassW(CLASS, Some(hinst));
        syscursor::restore();
    }
}
