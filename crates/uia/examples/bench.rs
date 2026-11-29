//! Live benchmark / verification of wm-uia on this desktop.
//!
//!   cargo run -p wm-uia --release --example bench -- [default|notepad|explorer|edge|all] [--tree]
//!
//! Only windows this example opens are touched (notepad, an Explorer window,
//! an Edge window with --new-window); they are closed by HWND at the end.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
use wm_core::win;
use wm_uia::{ElementAction, SnapshotOpts, Uia};

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn time<R>(n: usize, mut f: impl FnMut() -> R) -> (f64, R) {
    let mut ts = Vec::new();
    let mut last = None;
    for _ in 0..n {
        let t = Instant::now();
        last = Some(f());
        ts.push(t.elapsed().as_secs_f64() * 1e3);
    }
    (median(ts), last.unwrap())
}

fn new_window(before: &HashSet<isize>, pred: impl Fn(&wm_core::WindowInfo) -> bool, ms: u64) -> Option<isize> {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(ms) {
        for h in win::top_level_hwnds() {
            if before.contains(&h) || !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(win::hwnd(h)) }.as_bool() {
                continue;
            }
            let i = win::window_info(h, 0);
            if pred(&i) && !i.title.is_empty() {
                return Some(h);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn close(h: isize) {
    unsafe {
        let _ = PostMessageW(Some(win::hwnd(h)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

fn snap(u: &Uia, label: &str, opts: SnapshotOpts, n: usize, show_tree: bool) -> wm_uia::TreeSnapshot {
    let _ = u.snapshot(opts.clone()); // warm (first touch builds provider-side a11y trees)
    let (ms, s) = time(n, || u.snapshot(opts.clone()).unwrap());
    println!("\n== {label}: snapshot median {ms:.1} ms over {n} runs, {} elements, truncated={}", s.elements.len(), s.truncated);
    for t in u.last_timings() {
        println!(
            "   {:>7.1} ms (cache {:>6.1})  nodes {:>5}  elems {:>4}  {:<10} {}{}",
            t.ms,
            t.cache_ms,
            t.nodes,
            t.elements,
            t.process,
            t.name.chars().take(50).collect::<String>(),
            t.error.map(|e| format!("  ERROR {e}")).unwrap_or_default()
        );
    }
    if !s.failed_windows.is_empty() {
        println!("   failed: {:?}", s.failed_windows);
    }
    if show_tree {
        println!("{}", s.text);
    } else {
        let lines: Vec<&str> = s.text.lines().collect();
        for l in lines.iter().take(25) {
            println!("   | {l}");
        }
        if lines.len() > 25 {
            println!("   | ... ({} lines, {} chars)", lines.len(), s.text.len());
        }
    }
    s
}

fn main() {
    win::init_process();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let tree = args.iter().any(|a| a == "--tree");
    let what = args.iter().find(|a| !a.starts_with("--")).cloned().unwrap_or_else(|| "all".into());
    let all = what == "all";

    let t = Instant::now();
    let u = Uia::new().unwrap();
    println!("Uia::new {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
    let t = Instant::now();
    let f = u.focused().unwrap();
    println!("first call (client create + focused) {:.1} ms -> {:?}", t.elapsed().as_secs_f64() * 1e3, f.map(|e| (e.control_type, e.name)));

    if what == "inspect-notepad" {
        // Read-only: open Notepad, print tabs + document text, close.
        let before: HashSet<isize> = win::top_level_hwnds().into_iter().collect();
        let _ = std::process::Command::new("notepad.exe").spawn();
        if let Some(h) = new_window(&before, |w| w.process == "notepad" && w.is_app, 8000) {
            std::thread::sleep(Duration::from_millis(800));
            let s = u.snapshot(SnapshotOpts { windows: vec![h], ..Default::default() }).unwrap();
            println!("{}", s.text);
            println!("TEXT: {:?}", u.window_text(h, 3000, false).unwrap());
            close(h);
        }
        return;
    }

    if what == "hung-child" {
        // Child process: a visible window whose only thread stops pumping.
        use std::io::Write;
        use windows::Win32::UI::WindowsAndMessaging::*;
        use windows::core::w;
        unsafe {
            let h = CreateWindowExW(WINDOW_EX_STYLE(0), w!("Static"), w!("wm-uia hung test"), WS_OVERLAPPEDWINDOW | WS_VISIBLE, 100, 100, 300, 200, None, None, None, None).unwrap();
            println!("HWND {}", win::raw(h));
            let _ = std::io::stdout().flush();
            std::thread::sleep(Duration::from_secs(5));
            let _ = DestroyWindow(h);
        }
        return;
    }

    if what == "hung" {
        // A window in another process (our child) that does not respond: the
        // snapshot must give up after the UIA timeout instead of stalling.
        use std::io::BufRead;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("hung-child")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut rd = std::io::BufReader::new(child.stdout.take().unwrap());
        while !line.starts_with("HWND ") {
            line.clear();
            if rd.read_line(&mut line).unwrap() == 0 {
                break;
            }
        }
        let h: isize = line.trim().trim_start_matches("HWND ").parse().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let t = Instant::now();
        let s = u.snapshot(SnapshotOpts { windows: vec![h], ..Default::default() }).unwrap();
        println!("hung window snapshot returned in {:.0} ms, failed={:?}", t.elapsed().as_secs_f64() * 1e3, s.failed_windows);
        let t = Instant::now();
        let s = u.snapshot(SnapshotOpts::default()).unwrap();
        println!("next default snapshot {:.0} ms ({} elements) while it is still hung", t.elapsed().as_secs_f64() * 1e3, s.elements.len());
        let t = Instant::now();
        let r = u.find(Some(h), "x", 1);
        println!("find on hung window {:.0} ms -> {:?}", t.elapsed().as_secs_f64() * 1e3, r.map(|v| v.len()));
        let _ = child.wait();
        return;
    }

    if what == "close" {
        // Close one window this bench opened earlier (by HWND, hex).
        let h = args.iter().find_map(|a| win::parse_hwnd(a)).expect("hwnd");
        println!("closing 0x{h:X} {:?}", win::window_title(h));
        close(h);
        std::thread::sleep(Duration::from_millis(500));
        println!("still a window: {}", win::is_window(h));
        return;
    }

    if what == "list" {
        for w in win::enum_windows(win::EnumOpts { include_non_app: true, include_untitled: true, ..Default::default() }) {
            println!("0x{:X} {:<10} {:<32} app={} {:?} {}", w.hwnd, w.process, w.class, w.is_app, w.state, w.title);
        }
        return;
    }

    if what == "term" || what == "region" {
        // Read-only: text of any terminal window already open; region snapshot.
        for w in win::enum_windows(Default::default()) {
            if matches!(w.class.as_str(), "CASCADIA_HOSTING_WINDOW_CLASS" | "ConsoleWindowClass") {
                let (ms, t) = time(5, || u.window_text(w.hwnd, 400, true).unwrap());
                println!("window_text({} {:?}) median {ms:.1} ms tail:\n{t}\n", w.class, w.title);
            }
        }
        if what == "term" {
            let before: HashSet<isize> = win::top_level_hwnds().into_iter().collect();
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("cmd.exe")
                .raw_arg(r#"/c start "wm-uia-term" cmd.exe /k "echo wm-uia-terminal-test & ver""#)
                .spawn();
            let is_term = |w: &wm_core::WindowInfo| matches!(w.class.as_str(), "CASCADIA_HOSTING_WINDOW_CLASS" | "ConsoleWindowClass");
            if let Some(h) = new_window(&before, is_term, 8000) {
                std::thread::sleep(Duration::from_millis(800));
                let (ms, t) = time(5, || u.window_text(h, 400, true).unwrap());
                println!("window_text(own terminal {:?} {}) median {ms:.1} ms tail:\n{t}\n", win::window_class(h), win::window_title(h));
                let s = u.snapshot(SnapshotOpts { windows: vec![h], ..Default::default() }).unwrap();
                println!("terminal snapshot {:.1} ms:\n{}", s.elapsed_ms, s.text);
                close(h);
            } else {
                println!("terminal window not found");
            }
        }
        let r = wm_core::Rect::new(1500, 1020, 1920, 1080);
        let s = u.snapshot(SnapshotOpts { region: Some(r), ..Default::default() }).unwrap();
        println!("region {r} snapshot {:.1} ms:\n{}", s.elapsed_ms, s.text);
        for t in u.last_timings() {
            println!("   {:>7.1} ms nodes {:>4} {} {}", t.ms, t.nodes, t.process, t.name);
        }
        let (ms, _) = time(5, || u.snapshot(SnapshotOpts { region: Some(r), ..Default::default() }).unwrap());
        println!("region snapshot median {ms:.1} ms");
        return;
    }

    if what == "exp2" {
        use windows::Win32::UI::WindowsAndMessaging::{GW_CHILD, GW_HWNDNEXT, GetWindow, IsWindowVisible};
        let tb = wm_uia::targets::default_targets(None, false).into_iter().find(|t| t.name == "Taskbar").unwrap();
        unsafe {
            let mut c = GetWindow(win::hwnd(tb.hwnd), GW_CHILD).ok();
            while let Some(h) = c.filter(|h| !h.0.is_null()) {
                let hh = win::raw(h);
                let (ms1, _) = time(5, || wm_uia::bench_cache(hh, 3, false, true, 1).map(|r| r.0).unwrap_or(-1.0));
                let (ms7, r) = time(5, || wm_uia::bench_cache(hh, 23, true, true, 7).unwrap_or((-1.0, 0)));
                println!(
                    "child 0x{hh:X} {:<45} vis={} rect={} elem {ms1:.1} ms subtree {ms7:.1} ms nodes {}",
                    win::window_class(hh),
                    IsWindowVisible(h).as_bool(),
                    win::window_rect(hh),
                    r.1
                );
                c = GetWindow(h, GW_HWNDNEXT).ok();
            }
        }
        return;
    }

    if what == "exp" {
        let tg = wm_uia::targets::default_targets(None, false);
        for t in &tg {
            for (np, on, full, sc) in [(3, true, true, 7), (8, true, true, 7), (10, true, true, 7), (11, true, true, 7), (12, true, true, 7), (16, true, true, 7), (17, true, true, 7), (18, true, true, 7), (21, true, true, 7), (23, true, true, 7), (3, true, true, 7)] {
                let _ = wm_uia::bench_cache(t.hwnd, np, on, full, sc);
                let (ms, r) = time(7, || wm_uia::bench_cache(t.hwnd, np, on, full, sc).unwrap());
                println!("{:<8} scope {sc} props {np:>2} onscreen {on:<5} full {full:<5} -> {ms:>6.1} ms  nodes {}", t.name, r.1);
            }
        }
        return;
    }

    if all || what == "default" {
        let t = Instant::now();
        let tg = wm_uia::targets::default_targets(None, false);
        println!("\ndefault targets ({:.2} ms):", t.elapsed().as_secs_f64() * 1e3);
        for x in &tg {
            println!("   0x{:X} {:<12} primary={} {}", x.hwnd, x.process, x.primary, x.name);
        }
        snap(&u, "default set (foreground + popups + taskbar)", SnapshotOpts::default(), 7, false);
        if let Some(tb) = tg.iter().find(|t| t.name == "Taskbar") {
            snap(&u, "taskbar", SnapshotOpts { windows: vec![tb.hwnd], ..Default::default() }, 9, tree);
        }
        if let Some(c) = win::claude_windows().first() {
            let s = snap(&u, "claude (read only)", SnapshotOpts { windows: vec![c.hwnd], ..Default::default() }, 7, false);
            let s2 = u.snapshot(SnapshotOpts { windows: vec![c.hwnd], max_elements: 100000, ..Default::default() }).unwrap();
            println!("   claude unbudgeted: {} elements in {:.1} ms", s2.elements.len(), s2.elapsed_ms);
            let _ = s;
            let (ms, r) = time(9, || u.find(Some(c.hwnd), "claude", 5).unwrap());
            println!("   find(claude,\"claude\") median {ms:.1} ms -> {} hits {:?}", r.len(), r.first().map(|e| (&e.control_type, &e.name)));
            let (ms, r) = time(9, || u.find(Some(c.hwnd), "zzzz-no-such-text", 5).unwrap());
            println!("   find(claude, miss) median {ms:.1} ms -> {} hits", r.len());
            let (ms, _) = time(9, || u.focused().unwrap());
            println!("   focused() median {ms:.2} ms");
        }
    }

    let mut opened: Vec<isize> = Vec::new();

    if all || what == "notepad" {
        let before: HashSet<isize> = win::top_level_hwnds().into_iter().collect();
        let _ = std::process::Command::new("notepad.exe").spawn();
        match new_window(&before, |w| w.process == "notepad" && w.is_app, 8000) {
            None => println!("\nnotepad window not found"),
            Some(h) => {
                opened.push(h);
                std::thread::sleep(Duration::from_millis(700)); // let it finish building its UI
                let s = snap(&u, "notepad (opened by bench)", SnapshotOpts { windows: vec![h], ..Default::default() }, 9, true);
                if let Some(doc) = s.elements.iter().find(|e| e.control_type == "document" || e.control_type == "edit") {
                    let id = doc.id;
                    let (ms, r) = time(9, || u.act(id, ElementAction::Get).unwrap());
                    // Read-only on purpose: Notepad restores the user's session tabs.
                    println!("\nact(Get) median {ms:.2} ms:\n{}", r.chars().take(600).collect::<String>());
                    let (ms, r) = time(5, || u.window_text(h, 300, false).unwrap());
                    println!("window_text median {ms:.2} ms -> {r:?}");
                    let (ms, r) = time(9, || u.find(Some(h), "Notepad", 3).unwrap());
                    println!("find(notepad, \"Notepad\") median {ms:.2} ms -> {:?}", r.iter().map(|e| (e.id, &e.control_type, &e.name)).collect::<Vec<_>>());
                    let (ms, r) = time(9, || u.act(id, ElementAction::Focus).unwrap());
                    println!("act(Focus) median {ms:.2} ms -> {r}");
                }
                if let Some(mi) = s.elements.iter().find(|e| e.control_type == "menu item") {
                    let (ms, r) = time(5, || u.act(mi.id, ElementAction::Get).unwrap());
                    println!("act(Get menu item) median {ms:.2} ms -> {}", r.lines().next().unwrap_or(""));
                    // Open the File menu (popup), snapshot the default set, close it.
                    let t = Instant::now();
                    let r = u.act(mi.id, ElementAction::Expand);
                    println!("act(Expand) {:.2} ms -> {r:?}", t.elapsed().as_secs_f64() * 1e3);
                    std::thread::sleep(Duration::from_millis(400));
                    let tg = wm_uia::targets::default_targets(None, false);
                    println!("default targets with menu open: {:?}", tg.iter().map(|t| (&t.process, &t.name)).collect::<Vec<_>>());
                    let s2 = u.snapshot(SnapshotOpts::default()).unwrap();
                    println!("default snapshot with menu open ({:.1} ms):\n{}", s2.elapsed_ms, s2.text);
                    // Ids changed: re-resolve the menu item before collapsing.
                    if let Some(m2) = s2.elements.iter().find(|e| e.name == mi.name && e.control_type == "menu item") {
                        println!("act(Collapse) -> {:?}", u.act(m2.id, ElementAction::Collapse));
                    }
                }
            }
        }
    }

    if all || what == "explorer" {
        let before: HashSet<isize> = win::top_level_hwnds().into_iter().collect();
        let dir = std::env::current_dir().unwrap();
        let _ = std::process::Command::new("explorer.exe").arg(&dir).spawn();
        match new_window(&before, |w| w.class == "CabinetWClass", 8000) {
            None => println!("\nexplorer window not found"),
            Some(h) => {
                opened.push(h);
                std::thread::sleep(Duration::from_millis(1200));
                snap(&u, "explorer (opened by bench)", SnapshotOpts { windows: vec![h], ..Default::default() }, 9, tree);
                let (ms, r) = time(9, || u.find(Some(h), "Cargo", 5).unwrap());
                println!("find(explorer,\"Cargo\") median {ms:.2} ms -> {:?}", r.iter().map(|e| (e.id, &e.control_type, &e.name)).collect::<Vec<_>>());
                if let Some(e) = r.first() {
                    let (ms, x) = time(9, || u.act(e.id, ElementAction::Select { add: false }));
                    println!("act(Select) median {ms:.2} ms -> {x:?}");
                }
            }
        }
    }

    if all || what == "edge" || what == "chrome" {
        let (exe, pname) = if what == "chrome" {
            (r"C:\Program Files\Google\Chrome\Application\chrome.exe", "chrome")
        } else {
            (r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe", "msedge")
        };
        let before: HashSet<isize> = win::top_level_hwnds().into_iter().collect();
        let form = "data:text/html,<title>wm-uia form</title><h1>Form</h1><p>Some paragraph text.</p>\
<input aria-label='Query' value='abc'> <label><input type=checkbox>Agree</label> \
<button onclick=\"document.title='clicked '+document.querySelector('input').value\">Go</button>";
        let _ = std::process::Command::new(exe).args(["--new-window", "https://example.com", form]).spawn();
        match new_window(&before, |w| w.process == pname && w.is_app, 10000) {
            None => println!("\nedge window not found"),
            Some(h) => {
                opened.push(h);
                // Wait for the page title.
                let t = Instant::now();
                while t.elapsed() < Duration::from_secs(8) && !win::window_title(h).contains("Example") {
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(Duration::from_millis(500));
                snap(&u, "browser window (chrome + page)", SnapshotOpts { windows: vec![h], ..Default::default() }, 9, true);
                snap(&u, "browser DOM mode", SnapshotOpts { windows: vec![h], dom: true, ..Default::default() }, 9, true);
                let (ms, tabs) = time(9, || u.browser_tabs(h).unwrap());
                println!("\nbrowser_tabs median {ms:.2} ms -> {tabs:?}");
                let (ms, url) = time(9, || u.browser_url(h).unwrap());
                println!("browser_url median {ms:.2} ms -> {url:?}");
                let (ms, txt) = time(9, || u.page_text(h, 3000).unwrap());
                println!("page_text median {ms:.2} ms ->\n{txt}");
                // Second tab: a local form page to exercise fill / invoke / toggle.
                if let Some(form) = tabs.iter().find(|t| t.title.contains("wm-uia form")) {
                    let (ms, r) = time(1, || u.select_tab(h, form.index));
                    println!("select_tab(form) {ms:.2} ms -> {r:?}");
                    std::thread::sleep(Duration::from_millis(300));
                    let s = snap(&u, "browser form page DOM", SnapshotOpts { windows: vec![h], dom: true, ..Default::default() }, 5, true);
                    let by = |t: &str| s.elements.iter().find(|e| e.control_type == t).map(|e| e.id);
                    if let Some(id) = by("edit") {
                        let (ms, r) = time(5, || u.act(id, ElementAction::SetValue("typed by uia".into())));
                        println!("act(SetValue edit) median {ms:.2} ms -> {r:?}");
                        println!("   readback: {}", u.act(id, ElementAction::Get).unwrap().lines().filter(|l| !l.starts_with("class")).collect::<Vec<_>>().join(" | "));
                    }
                    if let Some(id) = by("check box") {
                        let (ms, r) = time(1, || u.act(id, ElementAction::Toggle));
                        println!("act(Toggle) {ms:.2} ms -> {r:?}");
                    }
                    if let Some(id) = by("button") {
                        let (ms, r) = time(1, || u.act(id, ElementAction::Invoke));
                        std::thread::sleep(Duration::from_millis(600));
                        let titles: Vec<String> = u.browser_tabs(h).unwrap().into_iter().map(|t| t.title).collect();
                        println!("act(Invoke) {ms:.2} ms -> {r:?}; tab titles now {titles:?}");
                    }
                    let (ms, r) = time(5, || u.page_text(h, 500).unwrap());
                    println!("page_text(form) median {ms:.2} ms -> {r:?}");
                    let _ = u.select_tab(h, 0);
                    std::thread::sleep(Duration::from_millis(300));
                }
                let s = u.snapshot(SnapshotOpts { windows: vec![h], dom: true, ..Default::default() }).unwrap();
                if let Some(l) = s.elements.iter().find(|e| e.control_type == "hyperlink") {
                    let (ms, r) = time(9, || u.act(l.id, ElementAction::Get).unwrap());
                    println!("act(Get link) median {ms:.2} ms -> {}", r.replace('\n', " | "));
                    let (ms, r) = time(9, || u.act(l.id, ElementAction::Focus).unwrap());
                    println!("act(Focus link) median {ms:.2} ms -> {r}");
                }
                let (ms, r) = time(9, || u.find(Some(h), "Learn more", 3).unwrap());
                println!("find(edge,\"Learn more\") median {ms:.2} ms -> {:?}", r.iter().map(|e| (e.id, &e.control_type, &e.name)).collect::<Vec<_>>());
            }
        }
    }

    for h in opened {
        close(h);
    }
    std::thread::sleep(Duration::from_millis(800));
    // Report any window we opened that is still there (e.g. a save prompt).
    for h in win::top_level_hwnds() {
        let i = win::window_info(h, 0);
        if (i.process == "notepad") && unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(win::hwnd(h)) }.as_bool() {
            println!("still open: 0x{:X} {} {}", h, i.process, i.title);
        }
    }
}
