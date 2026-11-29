//! Window stack analysis for the silent "hide these windows" composite and
//! the single-window occlusion test.
//!
//! Model: top-level windows in z-order (topmost first). Kept opaque windows
//! cover what is below them except their rounded corners. The repaint region
//! is the exact visible part of every hidden window (not a union box); it is
//! refilled bottom-to-top from the desktop background and every kept window
//! that shows through it.

use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use wm_core::Rect;
use wm_core::win::{self, hwnd};

use crate::HideSpec;
use crate::region::Region;

#[derive(Clone, Debug)]
pub struct Win {
    pub h: isize,
    /// DWM extended frame bounds (what WGC delivers).
    pub frame: Rect,
    /// Area to remove when hidden: GetWindowRect (includes the invisible
    /// resize border where the DWM shadow is drawn) unioned with the frame.
    pub outer: Rect,
    pub hidden: bool,
    /// Treated as covering what is below (not layered).
    pub opaque: bool,
    /// Rounded-corner radius in px (0 for maximized windows).
    pub corner: i32,
    pub maximized: bool,
}

/// Progman / WorkerW: the desktop itself (background + icons).
pub fn is_desktop_class(class: &str) -> bool {
    class == "Progman" || class == "WorkerW"
}

fn norm(p: &str) -> String {
    let p = p.trim().to_ascii_lowercase();
    p.strip_suffix(".exe").unwrap_or(&p).to_string()
}

/// Visible top-level windows, topmost first, excluding our own process,
/// cloaked/minimized windows, click-through overlays (unless explicitly
/// hidden) and the desktop windows (returned separately as `desktop`).
pub fn stack(hide: &HideSpec) -> (Vec<Win>, Option<isize>) {
    let own = win::own_pid();
    let procs: Vec<String> = hide.processes.iter().map(|p| norm(p)).filter(|p| !p.is_empty()).collect();
    let mut out = Vec::with_capacity(64);
    let mut desktop = None;
    for h in win::top_level_hwnds() {
        let w = hwnd(h);
        unsafe {
            if !IsWindowVisible(w).as_bool() || IsIconic(w).as_bool() {
                continue;
            }
        }
        if win::is_cloaked(h) {
            continue;
        }
        let pid = win::window_pid(h);
        if pid == own {
            continue;
        }
        let class = win::window_class(h);
        if is_desktop_class(&class) {
            if class == "Progman" {
                desktop = Some(h);
            }
            continue;
        }
        let frame = win::frame_rect(h);
        if frame.is_empty() {
            continue;
        }
        let ex = unsafe { GetWindowLongPtrW(w, GWL_EXSTYLE) } as u32;
        let layered = ex & WS_EX_LAYERED.0 != 0;
        let click_through = layered && ex & WS_EX_TRANSPARENT.0 != 0;
        let hidden = hide.hwnds.contains(&h) || (!procs.is_empty() && procs.contains(&win::process_name(pid)));
        if click_through && !hidden {
            continue;
        }
        let maximized = unsafe { IsZoomed(w).as_bool() };
        let dpi = unsafe { GetDpiForWindow(w) }.max(96) as i32;
        let corner = if maximized { 0 } else { (8 * dpi + 95) / 96 };
        let outer = if maximized { frame } else { shadow_bounds(win::window_rect(h).union(&frame), dpi) };
        out.push(Win { h, frame, outer, hidden, opaque: !layered, corner, maximized });
    }
    (out, desktop)
}

/// DWM drop shadow extent around a normal window, measured on Win11 at
/// 120 dpi (it fades out ~40 px below, ~30 px left/right, ~20 px above);
/// expressed at 96 dpi and scaled.
const SHADOW_96: (i32, i32, i32, i32) = (28, 20, 28, 44);

pub fn shadow_bounds(r: Rect, dpi: i32) -> Rect {
    let s = |v: i32| (v * dpi + 95) / 96;
    Rect::new(r.left - s(SHADOW_96.0), r.top - s(SHADOW_96.1), r.right + s(SHADOW_96.2), r.bottom + s(SHADOW_96.3))
}

/// The part of `w` that hides whatever is below it: the frame minus its four
/// corner squares (a "plus" shape of two rects).
pub fn opaque_rects(w: &Win) -> [Rect; 2] {
    let (f, r) = (w.frame, w.corner.min(w.frame.width() / 2).min(w.frame.height() / 2));
    [Rect::new(f.left + r, f.top, f.right - r, f.bottom), Rect::new(f.left, f.top + r, f.right, f.bottom - r)]
}

pub struct Plan {
    /// Exact region to repaint (inside `rect` and on a monitor).
    pub region: Region,
    /// Kept windows to repaint, bottom-to-top, with their clip.
    pub paint: Vec<(Win, Region)>,
}

/// Compute the repaint plan for capture rect `rect` on monitors `mons`.
pub fn plan(stack: &[Win], rect: Rect, mons: &[Rect]) -> Plan {
    // 1. visible parts of hidden windows
    let mut cover: Vec<Rect> = Vec::new();
    let mut region = Region::default();
    for w in stack {
        if w.hidden {
            let mut part = Region::from_rect(w.outer.intersect(&rect));
            for c in &cover {
                part.subtract(c);
            }
            region.add_region(&part);
        } else if w.opaque {
            cover.extend(opaque_rects(w).into_iter().filter(|r| !r.is_empty()));
        }
    }
    let mut on = Region::default();
    for m in mons {
        on.add_region(&region.intersect(m));
    }
    let mut region = on;
    region.coalesce();
    // 2. kept windows showing through it, skipping fully covered ones
    let mut paint = Vec::new();
    if !region.is_empty() {
        let mut above: Vec<Rect> = Vec::new();
        for w in stack.iter().filter(|w| !w.hidden) {
            let mut vis = region.intersect(&w.frame);
            for c in &above {
                if vis.is_empty() {
                    break;
                }
                vis.subtract(c);
            }
            if !vis.is_empty() {
                // clip = whole frame part inside the region (painted bottom-up,
                // so partially covered windows still blend correctly)
                paint.push((w.clone(), region.intersect(&w.frame)));
            }
            if w.opaque {
                above.extend(opaque_rects(w).into_iter().filter(|r| !r.is_empty()));
            }
        }
        paint.reverse();
    }
    Plan { region, paint }
}

/// True when a kept window above `target` (in `stack`, topmost first)
/// intersects `frame`.
pub fn occluded(stack: &[Win], target: isize, frame: &Rect) -> bool {
    for w in stack {
        if w.h == target {
            return false;
        }
        if w.frame.intersects(frame) {
            return true;
        }
    }
    // target not in the visible stack (cloaked, other desktop...)
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    fn w(h: isize, r: Rect, hidden: bool) -> Win {
        Win { h, frame: r, outer: r, hidden, opaque: true, corner: 0, maximized: false }
    }
    #[test]
    fn plan_exact_region_and_skip() {
        let mon = [Rect::new(0, 0, 1000, 1000)];
        // top: kept A covers part of hidden H; below: B fully under A (skip), C visible
        let a = w(1, Rect::new(0, 0, 300, 300), false);
        let hid = w(2, Rect::new(100, 100, 600, 600), true);
        let b = w(3, Rect::new(10, 10, 200, 200), false);
        let c = w(4, Rect::new(400, 400, 900, 900), false);
        let p = plan(&[a, hid, b, c], Rect::new(0, 0, 1000, 1000), &mon);
        assert_eq!(p.region.area(), 500 * 500 - 200 * 200);
        let ids: Vec<isize> = p.paint.iter().map(|(w, _)| w.h).collect();
        assert_eq!(ids, vec![4]); // A above region only at nothing (no corners), B fully covered
        // a second hidden window far away: separate rect, no union box
        let p = plan(
            &[w(1, Rect::new(0, 0, 10, 10), true), w(2, Rect::new(500, 500, 510, 510), true)],
            Rect::new(0, 0, 1000, 1000),
            &mon,
        );
        assert_eq!(p.region.area(), 200);
        // off-monitor parts are dropped
        let p = plan(&[w(1, Rect::new(900, 900, 1100, 1100), true)], Rect::new(0, 0, 2000, 2000), &mon);
        assert_eq!(p.region.area(), 100 * 100);
    }
    #[test]
    fn corners_bring_window_above_back() {
        let mon = [Rect::new(0, 0, 1000, 1000)];
        let mut a = w(1, Rect::new(100, 100, 300, 300), false);
        a.corner = 10;
        let hid = w(2, Rect::new(0, 0, 1000, 1000), true);
        let p = plan(&[a, hid], Rect::new(0, 0, 1000, 1000), &mon);
        assert_eq!(p.region.area(), 1000 * 1000 - (200 * 200 - 4 * 100));
        assert_eq!(p.paint.len(), 1);
        assert!(occluded(&[w(1, Rect::new(0, 0, 50, 50), false), w(2, Rect::new(40, 40, 90, 90), false)], 2, &Rect::new(40, 40, 90, 90)));
        assert!(!occluded(&[w(1, Rect::new(0, 0, 30, 30), false), w(2, Rect::new(40, 40, 90, 90), false)], 2, &Rect::new(40, 40, 90, 90)));
    }
}
