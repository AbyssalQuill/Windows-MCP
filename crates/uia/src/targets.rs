//! Which top-level windows a snapshot visits (spec-tools §2.1/§3.2), all Win32.

use wm_core::Rect;
use wm_core::win::{self, EnumOpts, WindowInfo};

#[derive(Clone, Debug)]
pub struct Target {
    pub hwnd: isize,
    /// HWND whose UIA subtree is read (differs from `hwnd` for the taskbar,
    /// where the XAML content bridge child holds everything useful and the
    /// legacy rebar/tray children cost ~15 ms extra).
    pub uia_hwnd: isize,
    /// Display name used in the tree (`window "..."`).
    pub name: String,
    pub process: String,
    pub is_browser: bool,
    /// Foreground or explicitly requested window (kept even if empty).
    pub primary: bool,
}

/// Process names from WINMCP_EXCLUDE_PROCESSES / WINDOWS_MCP_EXCLUDE_PROCESSES
/// (comma separated, case-insensitive, ".exe" optional).
pub fn excluded_processes() -> Vec<String> {
    let raw = wm_core::util::env_str("WINMCP_EXCLUDE_PROCESSES")
        .or_else(|| wm_core::util::env_str("WINDOWS_MCP_EXCLUDE_PROCESSES"))
        .unwrap_or_default();
    parse_list(&raw)
}

pub fn parse_list(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(|p| p.trim().to_ascii_lowercase())
        .map(|p| p.strip_suffix(".exe").map(str::to_string).unwrap_or(p))
        .filter(|p| !p.is_empty())
        .collect()
}

pub fn display_name(w: &WindowInfo) -> String {
    match w.class.as_str() {
        "Progman" | "WorkerW" => "Desktop".into(),
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => "Taskbar".into(),
        _ if w.title == "Microsoft.UI.Content.PopupWindowSiteBridge"
            || w.class == "Microsoft.UI.Content.PopupWindowSiteBridge" =>
        {
            "Context Menu".into()
        }
        _ if w.title.is_empty() => format!("({})", w.class),
        _ => w.title.clone(),
    }
}

/// Visible XAML content bridge child of a Win11 taskbar, if any.
fn taskbar_bridge(h: isize) -> Option<isize> {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, IsWindowVisible};
    let cls = wm_core::text::wide("Windows.UI.Composition.DesktopWindowContentBridge");
    let c = unsafe { FindWindowExW(Some(win::hwnd(h)), None, windows::core::PCWSTR(cls.as_ptr()), None) }.ok()?;
    (!c.0.is_null() && unsafe { IsWindowVisible(c) }.as_bool()).then(|| win::raw(c))
}

fn target(w: &WindowInfo, primary: bool) -> Target {
    let uia_hwnd = match w.class.as_str() {
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" => taskbar_bridge(w.hwnd).unwrap_or(w.hwnd),
        _ => w.hwnd,
    };
    Target { hwnd: w.hwnd, uia_hwnd, name: display_name(w), process: w.process.clone(), is_browser: w.is_browser, primary }
}

/// Classes of always-visible shell/IME/helper windows that never carry
/// useful UI (keeps the default set small).
fn junk_class(c: &str) -> bool {
    matches!(
        c,
        "MSCTFIME UI" | "IME" | "tooltips_class32" | "Windows.UI.Core.CoreWindow" | "WorkerW" | "Progman"
            | "EdgeUiInputTopWndClass" | "ApplicationManager_ImmersiveShellWindow" | "Internet Explorer_Hidden"
            | "ForegroundStaging" | "MultitaskingViewFrame" | "XamlExplorerHostIslandWindow_WASDK"
            | "CEF-OSC-WIDGET" | "NVOpenGLPbuffer" | "PseudoConsoleWindow"
    )
}

pub fn default_targets(region: Option<Rect>, dom: bool) -> Vec<Target> {
    let excl = excluded_processes();
    let vs = win::virtual_screen();
    let all: Vec<WindowInfo> = win::enum_windows(EnumOpts {
        include_untitled: true,
        include_non_app: true,
        include_minimized: false,
        skip_own: true,
    })
    .into_iter()
    .filter(|w| !excl.contains(&w.process))
    .collect();
    let fg = win::foreground_window();
    // Focus is decided before the exclusion filter: an excluded foreground
    // app still counts as "something focused" (no desktop icons then).
    let focused_any = fg.is_some_and(|h| !matches!(win::window_class(h).as_str(), "Progman" | "WorkerW" | ""));
    let focused = fg
        .and_then(|h| all.iter().find(|w| w.hwnd == h))
        .filter(|w| !matches!(w.class.as_str(), "Progman" | "WorkerW"));
    let active = focused.filter(|w| region.is_none_or(|r| w.frame.intersects(&r)));

    if dom {
        // The page of the foreground browser, else the topmost visible one.
        let b = active.filter(|w| w.is_browser).or_else(|| {
            all.iter().find(|w| w.is_browser && w.is_app && region.is_none_or(|r| w.frame.intersects(&r)))
        });
        return b.map(|w| vec![target(w, true)]).unwrap_or_default();
    }

    let mut out: Vec<Target> = Vec::new();
    if let Some(a) = active {
        out.push(target(a, true));
    }
    for w in &all {
        if Some(w.hwnd) == active.map(|a| a.hwnd) || w.rect.is_empty() || !w.rect.intersects(&vs) {
            continue;
        }
        let shell = matches!(w.class.as_str(), "Shell_TrayWnd" | "Shell_SecondaryTrayWnd");
        let in_region = region.is_some_and(|r| w.frame.intersects(&r));
        let keep = shell
            || (!w.is_app && !junk_class(&w.class) && region.is_none_or(|r| w.frame.intersects(&r)))
            || (w.is_app && in_region);
        if keep {
            out.push(target(w, false));
        }
    }
    // Desktop icons only when nothing is focused (spec §3.2).
    if !focused_any
        && let Some(p) = all.iter().find(|w| w.class == "Progman")
    {
        out.push(target(p, true));
    }
    out
}

/// Explicit HWND list -> targets (exclusion list still applies).
pub fn explicit_targets(hwnds: &[isize]) -> Vec<Target> {
    let excl = excluded_processes();
    hwnds
        .iter()
        .filter(|&&h| win::is_window(h))
        .map(|&h| win::window_info(h, 0))
        .filter(|w| !excl.contains(&w.process))
        .map(|w| target(&w, true))
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_exclusions() {
        assert_eq!(super::parse_list(" Chrome.exe, ,notepad;CLAUDE "), vec!["chrome", "notepad", "claude"]);
    }
}
