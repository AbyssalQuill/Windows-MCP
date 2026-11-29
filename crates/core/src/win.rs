//! Win32 helpers: process init, monitors, top-level windows, process names.
//! All sub-millisecond; no UIA here.

use std::collections::HashMap;
use std::sync::OnceLock;

use parking_lot::Mutex;
use serde::Serialize;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, TRUE};
use windows::core::BOOL;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PWSTR;

use crate::geom::{Point, Rect};
use crate::text::from_wide;

pub fn hwnd(h: isize) -> HWND {
    HWND(h as *mut core::ffi::c_void)
}
pub fn raw(h: HWND) -> isize {
    h.0 as isize
}

/// Call once at process start, before any window/UIA/capture call:
/// per-monitor DPI awareness v2 and 1 ms timer resolution.
pub fn init_process() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        windows::Win32::Media::timeBeginPeriod(1);
    });
}

pub fn own_pid() -> u32 {
    std::process::id()
}

// ---------------------------------------------------------------- monitors

#[derive(Clone, Debug, Serialize)]
pub struct Monitor {
    /// Zero-based index, ordered by the trailing number of the device name
    /// (\\.\DISPLAY1 -> 0 ...), matching what the model sees in `display=[i]`.
    pub index: usize,
    pub device: String,
    pub primary: bool,
    pub rect: Rect,
    pub work: Rect,
    pub dpi: u32,
    pub scale: f64,
    #[serde(skip)]
    pub hmon: isize,
}

unsafe extern "system" fn mon_cb(h: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
    let v = unsafe { &mut *(lp.0 as *mut Vec<Monitor>) };
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(h, &mut mi as *mut _ as *mut MONITORINFO) }.as_bool() {
        let r = mi.monitorInfo.rcMonitor;
        let w = mi.monitorInfo.rcWork;
        let (mut dx, mut dy) = (96u32, 96u32);
        let dpi = if unsafe { GetDpiForMonitor(h, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) }.is_ok() { dx } else { 96 };
        v.push(Monitor {
            index: 0,
            device: from_wide(&mi.szDevice),
            primary: mi.monitorInfo.dwFlags & 1 != 0,
            rect: Rect::new(r.left, r.top, r.right, r.bottom),
            work: Rect::new(w.left, w.top, w.right, w.bottom),
            dpi,
            scale: (dpi as f64 / 96.0 * 1e6).round() / 1e6,
            hmon: h.0 as isize,
        });
    }
    TRUE
}

fn device_number(d: &str) -> u32 {
    let digits: String = d.chars().rev().take_while(|c| c.is_ascii_digit()).collect();
    digits.chars().rev().collect::<String>().parse().unwrap_or(u32::MAX)
}

/// Active monitors sorted by device number; `index` assigned in that order.
pub fn monitors() -> Vec<Monitor> {
    let mut v: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(mon_cb), LPARAM(&mut v as *mut _ as isize));
    }
    v.sort_by_key(|m| (device_number(&m.device), m.rect.left, m.rect.top));
    for (i, m) in v.iter_mut().enumerate() {
        m.index = i;
    }
    v
}

pub fn virtual_screen() -> Rect {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        Rect::from_xywh(x, y, w, h)
    }
}

pub fn monitor_for_point(p: Point) -> Option<Monitor> {
    let h = unsafe { MonitorFromPoint(windows::Win32::Foundation::POINT { x: p.x, y: p.y }, MONITOR_DEFAULTTONEAREST) };
    monitors().into_iter().find(|m| m.hmon == h.0 as isize)
}

pub fn monitor_for_window(h: isize) -> Option<Monitor> {
    let m = unsafe { MonitorFromWindow(hwnd(h), MONITOR_DEFAULTTONEAREST) };
    monitors().into_iter().find(|x| x.hmon == m.0 as isize)
}

pub fn cursor_pos() -> Point {
    let mut p = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    Point::new(p.x, p.y)
}

// ---------------------------------------------------------------- processes

#[derive(Default)]
struct ProcCache {
    names: HashMap<u32, (String, String)>,
}

fn proc_cache() -> &'static Mutex<ProcCache> {
    static C: OnceLock<Mutex<ProcCache>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(ProcCache::default()))
}

/// Full image path of a process ("" if inaccessible).
pub fn process_path(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if ok { String::from_utf16_lossy(&buf[..len as usize]) } else { String::new() }
    }
}

/// Lower-case executable base name without extension ("chrome", "claude").
/// Cached per pid (validated against the image path on cache miss only).
pub fn process_name(pid: u32) -> String {
    if let Some((n, _)) = proc_cache().lock().names.get(&pid) {
        return n.clone();
    }
    let path = process_path(pid);
    let base = path.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase();
    let name = base.strip_suffix(".exe").unwrap_or(&base).to_string();
    let mut c = proc_cache().lock();
    if c.names.len() > 4096 {
        c.names.clear();
    }
    c.names.insert(pid, (name.clone(), path));
    name
}

pub fn is_browser_process(name: &str) -> bool {
    matches!(name, "chrome" | "msedge" | "firefox" | "brave" | "opera" | "vivaldi" | "chromium" | "arc")
}

// ---------------------------------------------------------------- windows

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum WinState {
    Normal,
    Minimized,
    Maximized,
    Hidden,
}

impl WinState {
    pub fn as_str(&self) -> &'static str {
        match self {
            WinState::Normal => "Normal",
            WinState::Minimized => "Minimized",
            WinState::Maximized => "Maximized",
            WinState::Hidden => "Hidden",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub class: String,
    pub pid: u32,
    /// Lower-case exe base name without ".exe".
    pub process: String,
    /// GetWindowRect (includes invisible resize borders).
    pub rect: Rect,
    /// DWM extended frame bounds (what the user sees; no shadow).
    pub frame: Rect,
    /// 0 = topmost in z-order.
    pub z: usize,
    pub state: WinState,
    pub topmost: bool,
    pub is_browser: bool,
    /// Has minimize/maximize boxes (app window, as opposed to popups/tool windows).
    pub is_app: bool,
}

pub fn window_title(h: isize) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd(h), &mut buf) };
    crate::text::clean(&String::from_utf16_lossy(&buf[..n.max(0) as usize]))
}

pub fn window_class(h: isize) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd(h), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn window_pid(h: isize) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd(h), Some(&mut pid)) };
    pid
}

pub fn window_rect(h: isize) -> Rect {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd(h), &mut r);
    }
    Rect::new(r.left, r.top, r.right, r.bottom)
}

pub fn frame_rect(h: isize) -> Rect {
    let mut r = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd(h),
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if ok && r.right > r.left { Rect::new(r.left, r.top, r.right, r.bottom) } else { window_rect(h) }
}

pub fn is_cloaked(h: isize) -> bool {
    let mut v: u32 = 0;
    let ok = unsafe { DwmGetWindowAttribute(hwnd(h), DWMWA_CLOAKED, &mut v as *mut _ as *mut _, 4) }.is_ok();
    ok && v != 0
}

pub fn is_window(h: isize) -> bool {
    unsafe { IsWindow(Some(hwnd(h))).as_bool() }
}

pub fn window_state(h: isize) -> WinState {
    unsafe {
        let w = hwnd(h);
        if IsIconic(w).as_bool() {
            WinState::Minimized
        } else if IsZoomed(w).as_bool() {
            WinState::Maximized
        } else if IsWindowVisible(w).as_bool() {
            WinState::Normal
        } else {
            WinState::Hidden
        }
    }
}

/// Foreground top-level window (GA_ROOT of GetForegroundWindow), retried
/// 3x10 ms when NULL during focus transitions.
pub fn foreground_window() -> Option<isize> {
    for i in 0..3 {
        let f = unsafe { GetForegroundWindow() };
        if !f.0.is_null() {
            let root = unsafe { GetAncestor(f, GA_ROOT) };
            let r = if root.0.is_null() { f } else { root };
            return Some(raw(r));
        }
        if i < 2 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    None
}

#[derive(Clone, Copy, Debug)]
pub struct EnumOpts {
    /// Include windows with no title.
    pub include_untitled: bool,
    /// Include tool windows / popups without min/max boxes.
    pub include_non_app: bool,
    /// Include minimized windows.
    pub include_minimized: bool,
    /// Skip windows owned by this process (our overlays).
    pub skip_own: bool,
}

impl Default for EnumOpts {
    fn default() -> Self {
        Self { include_untitled: false, include_non_app: false, include_minimized: true, skip_own: true }
    }
}

unsafe extern "system" fn enum_cb(h: HWND, lp: LPARAM) -> BOOL {
    let v = unsafe { &mut *(lp.0 as *mut Vec<isize>) };
    v.push(raw(h));
    TRUE
}

/// All top-level HWNDs in z-order (topmost first), unfiltered.
pub fn top_level_hwnds() -> Vec<isize> {
    let mut v: Vec<isize> = Vec::with_capacity(256);
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

pub fn window_info(h: isize, z: usize) -> WindowInfo {
    let pid = window_pid(h);
    let process = process_name(pid);
    let style = unsafe { GetWindowLongPtrW(hwnd(h), GWL_STYLE) } as u32;
    let ex = unsafe { GetWindowLongPtrW(hwnd(h), GWL_EXSTYLE) } as u32;
    let is_app = style & (WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0) != 0 && ex & WS_EX_TOOLWINDOW.0 == 0;
    WindowInfo {
        hwnd: h,
        title: window_title(h),
        class: window_class(h),
        pid,
        is_browser: is_browser_process(&process),
        process,
        rect: window_rect(h),
        frame: frame_rect(h),
        z,
        state: window_state(h),
        topmost: ex & WS_EX_TOPMOST.0 != 0,
        is_app,
    }
}

/// Visible, uncloaked top-level windows in z-order (topmost first).
pub fn enum_windows(opts: EnumOpts) -> Vec<WindowInfo> {
    let own = own_pid();
    let mut out = Vec::with_capacity(64);
    let mut z = 0usize;
    for h in top_level_hwnds() {
        let w = hwnd(h);
        if !unsafe { IsWindowVisible(w) }.as_bool() || is_cloaked(h) {
            continue;
        }
        let info = window_info(h, z);
        z += 1;
        if opts.skip_own && info.pid == own {
            continue;
        }
        if !opts.include_untitled && info.title.is_empty() {
            continue;
        }
        if !opts.include_non_app && !info.is_app {
            continue;
        }
        if !opts.include_minimized && info.state == WinState::Minimized {
            continue;
        }
        if info.state != WinState::Minimized && info.rect.is_empty() {
            continue;
        }
        out.push(info);
    }
    out
}

/// Find app windows by fuzzy title / process name. Accepts "0x1234" or a
/// decimal HWND too. Best match first.
pub fn find_windows(query: &str) -> Vec<WindowInfo> {
    let q = query.trim();
    if let Some(h) = parse_hwnd(q) {
        if is_window(h) {
            return vec![window_info(h, 0)];
        }
    }
    let wins = enum_windows(EnumOpts { include_non_app: true, ..Default::default() });
    let mut scored: Vec<(u32, WindowInfo)> = wins
        .into_iter()
        .filter_map(|w| {
            let s = crate::fuzzy::score(q, &w.title).max(crate::fuzzy::score(q, &w.process).saturating_sub(2));
            (s >= 70).then_some((s + if w.is_app { 1 } else { 0 }, w))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.z.cmp(&b.1.z)));
    scored.into_iter().map(|(_, w)| w).collect()
}

pub fn parse_hwnd(s: &str) -> Option<isize> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        isize::from_str_radix(hex, 16).ok()
    } else if s.chars().all(|c| c.is_ascii_digit()) && !s.is_empty() && s.len() > 3 {
        s.parse().ok()
    } else {
        None
    }
}

/// The Claude desktop app's main windows (process "claude"), largest first.
pub fn claude_windows() -> Vec<WindowInfo> {
    let mut v: Vec<WindowInfo> = enum_windows(EnumOpts { include_untitled: true, include_non_app: true, ..Default::default() })
        .into_iter()
        .filter(|w| w.process == "claude")
        .collect();
    v.sort_by_key(|w| std::cmp::Reverse(w.frame.area()));
    v
}

/// Windows to treat as "excluded" for capture: process names (case-insensitive,
/// with or without .exe) and explicit HWNDs. Returns them in z-order.
pub fn windows_matching(processes: &[String], hwnds: &[isize]) -> Vec<WindowInfo> {
    let procs: Vec<String> = processes
        .iter()
        .map(|p| p.trim().to_ascii_lowercase().trim_end_matches(".exe").to_string())
        .filter(|p| !p.is_empty())
        .collect();
    enum_windows(EnumOpts { include_untitled: true, include_non_app: true, include_minimized: false, skip_own: true })
        .into_iter()
        .filter(|w| procs.iter().any(|p| *p == w.process) || hwnds.contains(&w.hwnd))
        .collect()
}
