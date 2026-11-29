//! Start-menu app index (shell:AppsFolder), launch with new-window
//! detection, and window operations (switch / move-resize / show / dock).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::{CloseHandle, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IBindCtx,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId, GetProcessId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::Shell::{
    AO_NONE, ApplicationActivationManager, BHID_EnumItems, FOLDERID_AppsFolder, IApplicationActivationManager,
    IEnumShellItems, IShellItem, KF_FLAG_DEFAULT, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS,
    SHELLEXECUTEINFOW, SHGetKnownFolderItem, SIGDN, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR};
use wm_core::win::{self, hwnd};
use wm_core::{Rect, WindowInfo, fuzzy};

#[derive(Clone, Debug, serde::Serialize)]
pub struct AppEntry {
    pub name: String,
    /// AUMID or file path (as Get-StartApps / shell:AppsFolder reports).
    pub id: String,
}

// ------------------------------------------------------------------ COM

/// Run `f` on a fresh STA thread with COM initialised (shell APIs want STA).
fn in_sta<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::spawn(move || unsafe {
        let ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
        let r = f();
        if ok {
            CoUninitialize();
        }
        r
    })
    .join()
    .expect("shell thread panicked")
}

fn display_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    unsafe {
        let p = item.GetDisplayName(kind).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn enumerate_apps() -> anyhow::Result<Vec<AppEntry>> {
    in_sta(|| unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let en: IEnumShellItems = folder.BindToHandler(None::<&IBindCtx>, &BHID_EnumItems)?;
        let mut out = Vec::with_capacity(512);
        let mut seen = HashSet::new();
        loop {
            let mut items: Vec<Option<IShellItem>> = vec![None; 64];
            let mut n = 0u32;
            let _ = en.Next(&mut items, Some(&mut n));
            if n == 0 {
                break;
            }
            for it in items.iter().take(n as usize).flatten() {
                let (Some(name), Some(id)) = (display_name(it, SIGDN_NORMALDISPLAY), display_name(it, SIGDN_PARENTRELATIVEPARSING)) else {
                    continue;
                };
                if !name.is_empty() && seen.insert((name.to_lowercase(), id.to_lowercase())) {
                    out.push(AppEntry { name, id });
                }
            }
        }
        Ok(out)
    })
}

struct Index {
    at: Instant,
    apps: Arc<Vec<AppEntry>>,
}

fn index() -> &'static Mutex<Option<Index>> {
    static I: OnceLock<Mutex<Option<Index>>> = OnceLock::new();
    I.get_or_init(|| Mutex::new(None))
}

static REFRESHING: AtomicBool = AtomicBool::new(false);
const REFRESH_AFTER: Duration = Duration::from_secs(300);

fn rebuild() -> anyhow::Result<Arc<Vec<AppEntry>>> {
    let apps = Arc::new(enumerate_apps()?);
    *index().lock() = Some(Index { at: Instant::now(), apps: apps.clone() });
    Ok(apps)
}

fn cached() -> anyhow::Result<(Arc<Vec<AppEntry>>, Duration)> {
    let hit = index().lock().as_ref().map(|i| (i.apps.clone(), i.at.elapsed()));
    match hit {
        Some((apps, age)) => {
            if age > REFRESH_AFTER && !REFRESHING.swap(true, Ordering::SeqCst) {
                std::thread::spawn(|| {
                    let _ = rebuild();
                    REFRESHING.store(false, Ordering::SeqCst);
                });
            }
            Ok((apps, age))
        }
        None => Ok((rebuild()?, Duration::ZERO)),
    }
}

/// Start-menu index (shell:AppsFolder via IShellItem enumeration, cached
/// in memory and refreshed in the background every 5 min / on miss).
pub fn list_apps() -> anyhow::Result<Vec<AppEntry>> {
    Ok(cached()?.0.as_ref().clone())
}

/// Build the app index in the background (call at startup).
pub fn warm_up() {
    std::thread::spawn(|| {
        let _ = cached();
    });
}

/// English-ish alias from an app id, so "notepad" finds a localized
/// "记事本": AUMID package name ("Microsoft.WindowsNotepad_8wek..!App" ->
/// "Windows Notepad"), or the file stem of a path ("...\\chrome.exe" -> "chrome").
pub(crate) fn id_alias(id: &str) -> String {
    let looks_path = id.contains('\\') || id.contains(':') || id.contains('/');
    let raw = if id.contains('!') && !looks_path {
        let pkg = id.split(['_', '!']).next().unwrap_or("");
        pkg.rsplit('.').next().unwrap_or(pkg).to_string()
    } else {
        let last = id.rsplit(['\\', '/']).next().unwrap_or(id);
        last.rsplit_once('.').map_or(last, |(a, _)| a).to_string()
    };
    let mut o = String::with_capacity(raw.len() + 4);
    let mut prev_lower = false;
    for c in raw.chars() {
        if c.is_uppercase() && prev_lower {
            o.push(' ');
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        o.push(c);
    }
    o
}

fn app_score(q: &str, a: &AppEntry) -> u32 {
    fuzzy::score(q, &a.name).max(fuzzy::score(q, &id_alias(&a.id)).saturating_sub(2))
}

/// Best Start-menu match for `name` (fuzzy cutoff 70, against the display
/// name and the id alias), rebuilding the index once on a miss if it is
/// older than 10 s.
pub fn find_app(name: &str) -> anyhow::Result<Option<AppEntry>> {
    let pick = |apps: &[AppEntry]| {
        let mut best: Option<(u32, &AppEntry)> = None;
        for a in apps {
            let s = app_score(name, a);
            if s >= 70 && best.is_none_or(|(b, _)| s > b) {
                best = Some((s, a));
            }
        }
        best.map(|(_, a)| a.clone())
    };
    let (apps, age) = cached()?;
    if let Some(a) = pick(&apps) {
        return Ok(Some(a));
    }
    if age > Duration::from_secs(10) {
        return Ok(pick(&rebuild()?));
    }
    Ok(None)
}

// ------------------------------------------------------------------ launch

fn title_case(s: &str) -> String {
    s.split(' ')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c.flat_map(|x| x.to_lowercase())).collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Windows command-line quoting for one argument.
fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) {
        return a.to_string();
    }
    let mut o = String::from("\"");
    let mut bs = 0;
    for c in a.chars() {
        match c {
            '\\' => bs += 1,
            '"' => {
                o.push_str(&"\\".repeat(bs * 2 + 1));
                o.push('"');
                bs = 0;
            }
            _ => {
                o.push_str(&"\\".repeat(bs));
                o.push(c);
                bs = 0;
            }
        }
    }
    o.push_str(&"\\".repeat(bs * 2));
    o.push('"');
    o
}

fn join_args(args: &[String]) -> String {
    args.iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ")
}

fn shell_execute(file: &str, params: &str, cwd: Option<&str>) -> anyhow::Result<Option<u32>> {
    let (file, params, cwd) = (file.to_string(), params.to_string(), cwd.map(str::to_string));
    in_sta(move || unsafe {
        let f = HSTRING::from(file.as_str());
        let p = HSTRING::from(params.as_str());
        let d = cwd.as_deref().map(HSTRING::from);
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: PCWSTR::null(),
            lpFile: PCWSTR(f.as_ptr()),
            lpParameters: if params.is_empty() { PCWSTR::null() } else { PCWSTR(p.as_ptr()) },
            lpDirectory: d.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        ShellExecuteExW(&mut sei).map_err(|e| anyhow::anyhow!("ShellExecuteEx({file}) failed: {}", e.message()))?;
        if sei.hProcess.is_invalid() || sei.hProcess.0.is_null() {
            return Ok(None);
        }
        let pid = GetProcessId(sei.hProcess);
        let _ = CloseHandle(sei.hProcess);
        Ok((pid != 0).then_some(pid))
    })
}

fn activate_aumid(aumid: &str, args: &str) -> anyhow::Result<u32> {
    let (aumid, args) = (aumid.to_string(), args.to_string());
    in_sta(move || unsafe {
        let m: IApplicationActivationManager = CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)?;
        let pid = m.ActivateApplication(&HSTRING::from(aumid.as_str()), &HSTRING::from(args.as_str()), AO_NONE)?;
        Ok(pid)
    })
}

fn visible_set() -> HashSet<isize> {
    win::top_level_hwnds()
        .into_iter()
        .filter(|&h| unsafe { IsWindowVisible(hwnd(h)) }.as_bool() && !win::is_cloaked(h))
        .collect()
}

struct Want {
    pid: Option<u32>,
    names: Vec<String>,
    exe: Option<String>,
}

impl Want {
    fn matches(&self, w: &WindowInfo) -> bool {
        if w.pid == wm_core::win::own_pid() || !(w.is_app || !w.title.is_empty()) {
            return false;
        }
        self.pid == Some(w.pid)
            || self.exe.as_deref() == Some(w.process.as_str())
            || self.names.iter().filter(|n| !n.is_empty()).any(|n| fuzzy::score(n, &w.title) >= 70 || fuzzy::score(n, &w.process) >= 70)
    }
}

/// Poll every 10 ms for a new visible top-level window matching `want`; a
/// single-instance app that reuses its window is caught when a matching
/// window becomes foreground.
fn wait_window(before: &HashSet<isize>, fg0: Option<isize>, want: &Want, wait_ms: u64) -> Option<WindowInfo> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        for h in win::top_level_hwnds() {
            if before.contains(&h) || !unsafe { IsWindowVisible(hwnd(h)) }.as_bool() || win::is_cloaked(h) {
                continue;
            }
            let w = win::window_info(h, 0);
            if !w.rect.is_empty() && want.matches(&w) {
                return Some(w);
            }
        }
        if let Some(fg) = win::foreground_window().filter(|f| Some(*f) != fg0) {
            let w = win::window_info(fg, 0);
            if want.matches(&w) {
                return Some(w);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Launch by fuzzy Start-menu name (cutoff 70) or, when `path` is given,
/// that executable with `args`/`cwd`. Waits up to `wait_ms` for a new
/// top-level window of the process (EnumWindows poll every 10 ms; for
/// AUMID launches match a window that appeared after launch whose title or
/// process fuzzy-matches the name). Returns (message, window if found).
pub fn launch(
    name: Option<&str>,
    path: Option<&str>,
    args: &[String],
    cwd: Option<&str>,
    wait_ms: u64,
) -> anyhow::Result<(String, Option<WindowInfo>)> {
    let cwd = cwd.map(str::trim).filter(|c| !c.is_empty());
    if let Some(c) = cwd
        && !std::path::Path::new(c).is_dir() {
            anyhow::bail!("Working directory does not exist: {c}");
        }
    let t0 = Instant::now();
    let (label, pid, want_names, exe_stem, show_pid);
    let before = visible_set();
    let fg0 = win::foreground_window();
    if let Some(p) = path.map(str::trim).filter(|p| !p.is_empty()) {
        let pb = std::path::absolute(p).unwrap_or_else(|_| p.into());
        if !pb.exists() {
            anyhow::bail!("Executable does not exist: {}", pb.display());
        }
        let stem = pb.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let is_exe = pb.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"));
        pid = if is_exe {
            let mut cmd = std::process::Command::new(&pb);
            cmd.args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            if let Some(c) = cwd {
                cmd.current_dir(c);
            }
            let child = cmd.spawn().map_err(|e| anyhow::anyhow!("Failed to start {}: {e}", pb.display()))?;
            Some(child.id())
        } else {
            shell_execute(&pb.to_string_lossy(), &join_args(args), cwd)?
        };
        exe_stem = is_exe.then(|| stem.to_lowercase());
        want_names = vec![name.unwrap_or(&stem).to_string()];
        label = stem;
        show_pid = true;
    } else {
        let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) else {
            anyhow::bail!("Provide name (Start-menu app) or path (executable) to launch.");
        };
        let Some(app) = find_app(n)? else { return Ok((format!("{} not found in start menu.", title_case(n)), None)) };
        let params = join_args(args);
        let looks_path = app.id.contains('\\') || app.id.contains(':');
        pid = if app.id.contains('!') && !looks_path {
            match activate_aumid(&app.id, &params) {
                Ok(p) => Some(p),
                Err(_) => shell_execute(&format!("shell:AppsFolder\\{}", app.id), &params, cwd)?,
            }
        } else {
            shell_execute(&format!("shell:AppsFolder\\{}", app.id), &params, cwd)?
        };
        let id_stem = std::path::Path::new(&app.id).file_stem().map(|s| s.to_string_lossy().to_lowercase());
        exe_stem = id_stem.filter(|_| app.id.to_lowercase().ends_with(".exe"));
        want_names = vec![n.to_string(), app.name.clone(), id_alias(&app.id)];
        label = app.name;
        show_pid = false;
    }
    let want = Want { pid, names: want_names, exe: exe_stem };
    let found = wait_window(&before, fg0, &want, wait_ms);
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let pid_txt = match (show_pid, pid) {
        (true, Some(p)) => format!("pid {p}, "),
        _ => String::new(),
    };
    match found {
        Some(w) => {
            if win::foreground_window() != Some(w.hwnd) {
                let _ = bring_to_front(w.hwnd, 150);
            }
            Ok((format!("{label} launched ({pid_txt}window \"{}\", 0x{:X}) in {ms:.0} ms.", w.title, w.hwnd), Some(w)))
        }
        None => {
            let p = if show_pid { pid.map(|p| format!(" (pid {p})")).unwrap_or_default() } else { String::new() };
            Ok((format!("Launching {label}{p} sent, but window not detected yet."), None))
        }
    }
}

// ------------------------------------------------------------------ foreground

fn key_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                time: 0,
                dwExtraInfo: 0x574D_4350,
            },
        },
    }
}

fn try_foreground(h: isize, alt_trick: bool) {
    unsafe {
        let w = hwnd(h);
        let fg = GetForegroundWindow();
        let cur = GetCurrentThreadId();
        let fg_tid = if fg.0.is_null() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let tgt_tid = GetWindowThreadProcessId(w, None);
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let mut attached = Vec::new();
        for t in [fg_tid, tgt_tid] {
            if t != 0 && t != cur && !attached.contains(&t) && AttachThreadInput(cur, t, true).as_bool() {
                attached.push(t);
            }
        }
        if alt_trick {
            // Alt held lets SetForegroundWindow through; VK 0xE8 (unassigned)
            // between down and up keeps Alt from opening a menu bar.
            let _ = SendInput(&[key_input(0x12, false)], std::mem::size_of::<INPUT>() as i32);
        }
        let _ = SetForegroundWindow(w);
        let _ = BringWindowToTop(w);
        let _ = SetWindowPos(w, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_ASYNCWINDOWPOS);
        if alt_trick {
            let ev = [key_input(0xE8, false), key_input(0xE8, true), key_input(0x12, true)];
            let _ = SendInput(&ev, std::mem::size_of::<INPUT>() as i32);
        }
        for t in attached.into_iter().rev() {
            let _ = AttachThreadInput(cur, t, false);
        }
    }
}

/// Foreground `h`: plain attempt, then the Alt trick; verified within `timeout_ms`.
fn bring_to_front(h: isize, timeout_ms: u64) -> bool {
    let t0 = Instant::now();
    try_foreground(h, false);
    let mut alt_done = false;
    loop {
        if win::foreground_window() == Some(h) {
            return true;
        }
        let el = t0.elapsed();
        if !alt_done && el >= Duration::from_millis(30) {
            try_foreground(h, true);
            alt_done = true;
        }
        if el >= Duration::from_millis(timeout_ms) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn check_window(h: isize) -> anyhow::Result<String> {
    if !win::is_window(h) {
        anyhow::bail!("Window 0x{h:X} no longer exists.");
    }
    let t = win::window_title(h);
    Ok(if t.is_empty() { format!("0x{h:X}") } else { t })
}

fn wait_until(timeout_ms: u64, mut f: impl FnMut() -> bool) -> bool {
    let t0 = Instant::now();
    loop {
        if f() {
            return true;
        }
        if t0.elapsed() >= Duration::from_millis(timeout_ms) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Bring to foreground (restore if minimized; AttachThreadInput dance;
/// verify GetForegroundWindow within 300 ms).
pub fn switch_to(hwnd_: isize) -> anyhow::Result<String> {
    let title = check_window(hwnd_)?;
    let was_min = unsafe { IsIconic(hwnd(hwnd_)) }.as_bool();
    if !was_min && win::foreground_window() == Some(hwnd_) {
        return Ok(format!("Switched to {title} window."));
    }
    if was_min {
        unsafe {
            let _ = ShowWindowAsync(hwnd(hwnd_), SW_RESTORE);
        }
    }
    if !bring_to_front(hwnd_, 300) {
        anyhow::bail!("Failed to bring {title} to the foreground within 300 ms.");
    }
    if was_min {
        wait_until(300, || !unsafe { IsIconic(hwnd(hwnd_)) }.as_bool());
        Ok(format!("Restored {title} from minimized and switched to it."))
    } else {
        Ok(format!("Switched to {title} window."))
    }
}

// ------------------------------------------------------------------ geometry

/// Leave maximized/minimized state straight into (about) `target` with one
/// SetWindowPlacement, instead of a restore to the old rect plus a move.
/// `place_frame` then corrects the exact borders.
fn restore_into(h: isize, target: Rect) {
    let w = hwnd(h);
    unsafe {
        if !(IsZoomed(w).as_bool() || IsIconic(w).as_bool()) {
            return;
        }
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let ok = GetWindowPlacement(w, &mut wp).is_ok() && {
            // Restored invisible borders: a maximized standard frame overhangs
            // by the full sizing frame, one px more than the restored
            // invisible border (8 vs 7 here); minimized windows have no
            // usable rect, so assume the common 7 px.
            let (l, r, b) = if IsZoomed(w).as_bool() {
                let (wr, fr) = (win::window_rect(h), win::frame_rect(h));
                ((fr.left - wr.left - 1).max(0), (wr.right - fr.right - 1).max(0), (wr.bottom - fr.bottom - 1).max(0))
            } else {
                (7, 7, 7)
            };
            // Workspace coordinates: relative to the primary monitor's work area.
            let (ox, oy) = win::monitors()
                .into_iter()
                .find(|m| m.primary)
                .map_or((0, 0), |m| (m.work.left - m.rect.left, m.work.top - m.rect.top));
            wp.rcNormalPosition = windows::Win32::Foundation::RECT {
                left: target.left - l - ox,
                top: target.top - oy,
                right: target.right + r - ox,
                bottom: target.bottom + b - oy,
            };
            wp.showCmd = SW_SHOWNORMAL.0 as u32;
            wp.flags = WINDOWPLACEMENT_FLAGS(0);
            SetWindowPlacement(w, &wp).is_ok()
        };
        if !ok {
            let _ = ShowWindowAsync(w, SW_RESTORE);
        }
        wait_until(500, || !IsZoomed(w).as_bool() && !IsIconic(w).as_bool());
    }
}

fn check_responsive(h: isize) -> anyhow::Result<()> {
    if unsafe { IsHungAppWindow(hwnd(h)) }.as_bool() {
        anyhow::bail!("Window 0x{h:X} is not responding; try again later.");
    }
    Ok(())
}

/// Place the window so its VISIBLE frame (DWM extended frame bounds) is
/// `target`: the invisible resize borders (GetWindowRect minus the frame)
/// are added around it. Returns the resulting frame.
fn place_frame(h: isize, target: Rect) -> Rect {
    let w = hwnd(h);
    for _ in 0..2 {
        let wr = win::window_rect(h);
        let fr = win::frame_rect(h);
        let (l, t, r, b) = (fr.left - wr.left, fr.top - wr.top, wr.right - fr.right, wr.bottom - fr.bottom);
        let want = Rect::new(target.left - l, target.top - t, target.right + r, target.bottom + b);
        unsafe {
            let _ = SetWindowPos(
                w,
                None,
                want.left,
                want.top,
                want.width(),
                want.height(),
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS,
            );
        }
        wait_until(300, || win::window_rect(h) == want || win::frame_rect(h) == target);
        // Size constraints (min size) or a DPI change across monitors can
        // leave the frame off; a second pass with fresh borders fixes DPI.
        let now = win::frame_rect(h);
        if now == target || win::window_rect(h) != want {
            return now;
        }
    }
    win::frame_rect(h)
}

fn describe_place(title: &str, target: Rect, got: Rect) -> String {
    let mut s = format!("{title} resized to {}x{} at {},{}.", got.width(), got.height(), got.left, got.top);
    if got != target {
        s.push_str(&format!(" (requested {}x{} at {},{}; the app limited it)", target.width(), target.height(), target.left, target.top));
    }
    s
}

/// Move/resize (restores from maximized first when needed). `rect` is the
/// visible frame (what screenshots show); invisible borders are compensated.
pub fn set_rect(hwnd_: isize, rect: Rect) -> anyhow::Result<String> {
    let title = check_window(hwnd_)?;
    if rect.width() <= 0 || rect.height() <= 0 {
        anyhow::bail!("Window size must be positive (got {}x{}).", rect.width(), rect.height());
    }
    check_responsive(hwnd_)?;
    restore_into(hwnd_, rect);
    let got = place_frame(hwnd_, rect);
    Ok(describe_place(&title, rect, got))
}

/// "minimize" | "maximize" | "restore" | "close" (WM_CLOSE).
pub fn show(hwnd_: isize, how: &str) -> anyhow::Result<String> {
    let title = check_window(hwnd_)?;
    let w = hwnd(hwnd_);
    let how = how.trim().to_ascii_lowercase();
    unsafe {
        match how.as_str() {
            "minimize" | "minimise" => {
                let _ = ShowWindowAsync(w, SW_MINIMIZE);
                wait_until(500, || IsIconic(w).as_bool());
                Ok(format!("Minimized {title}."))
            }
            "maximize" | "maximise" => {
                let _ = ShowWindowAsync(w, SW_MAXIMIZE);
                wait_until(500, || IsZoomed(w).as_bool());
                Ok(format!("Maximized {title}."))
            }
            "restore" => {
                let _ = ShowWindowAsync(w, SW_RESTORE);
                wait_until(500, || !IsZoomed(w).as_bool() && !IsIconic(w).as_bool());
                Ok(format!("Restored {title}."))
            }
            "close" => {
                PostMessageW(Some(w), WM_CLOSE, WPARAM(0), LPARAM(0))?;
                if wait_until(500, || !IsWindow(Some(w)).as_bool()) {
                    Ok(format!("Closed {title}."))
                } else {
                    Ok(format!("Asked {title} to close; it is still open (it may be showing a save prompt)."))
                }
            }
            o => anyhow::bail!("how must be minimize, maximize, restore or close (got {o:?})"),
        }
    }
}

/// Visible frame for docking to `side` of `work` with `width` px.
pub(crate) fn dock_rect(work: Rect, side: &str, width: i32) -> anyhow::Result<Rect> {
    let w = width.clamp(1, work.width());
    match side.trim().to_ascii_lowercase().as_str() {
        "right" => Ok(Rect::new(work.right - w, work.top, work.right, work.bottom)),
        "left" => Ok(Rect::new(work.left, work.top, work.left + w, work.bottom)),
        o => anyhow::bail!("side must be left or right (got {o:?})"),
    }
}

/// Dock a window to the left/right of the work area of its monitor with
/// `width` physical px (Claude's minimum is 768), full work-area height.
/// The VISIBLE frame lands flush with the work-area edge.
pub fn dock(hwnd_: isize, side: &str, width: i32) -> anyhow::Result<String> {
    let title = check_window(hwnd_)?;
    let mon = win::monitor_for_window(hwnd_).ok_or_else(|| anyhow::anyhow!("No monitor found for window 0x{hwnd_:X}."))?;
    let target = dock_rect(mon.work, side, width)?;
    check_responsive(hwnd_)?;
    let t0 = Instant::now();
    restore_into(hwnd_, target);
    let t1 = t0.elapsed().as_secs_f64() * 1000.0;
    let after = (win::frame_rect(hwnd_), win::window_rect(hwnd_));
    let got = place_frame(hwnd_, target);
    if std::env::var_os("WINMCP_DEBUG").is_some() {
        eprintln!("[dock] restore {t1:.1} ms -> {after:?}, place {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0 - t1);
    }
    let mut s = format!(
        "Docked {title} to the {} of the work area: {}x{} at {},{}.",
        side.trim().to_ascii_lowercase(),
        got.width(),
        got.height(),
        got.left,
        got.top
    );
    if got != target {
        s.push_str(&format!(" (requested {}x{} at {},{}; the app limited it)", target.width(), target.height(), target.left, target.top));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn helpers() {
        assert_eq!(title_case("visual studio code"), "Visual Studio Code");
        assert_eq!(id_alias("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"), "Windows Notepad");
        assert_eq!(id_alias("{6D809377-6AF0-444B-8957-A3773F02200E}\\Google\\Chrome\\Application\\chrome.exe"), "chrome");
        let a = AppEntry { name: "记事本".into(), id: "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".into() };
        assert!(app_score("notepad", &a) >= 88);
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg("x\\\"y"), "\"x\\\\\\\"y\"");
        assert_eq!(quote_arg("C:\\dir\\"), "C:\\dir\\");
        assert_eq!(quote_arg("C:\\my dir\\"), "\"C:\\my dir\\\\\"");
        let work = Rect::new(0, 0, 1920, 1032);
        assert_eq!(dock_rect(work, "right", 768).unwrap(), Rect::new(1152, 0, 1920, 1032));
        assert_eq!(dock_rect(work, "LEFT", 5000).unwrap(), work);
        assert!(dock_rect(work, "top", 5).is_err());
    }
}
