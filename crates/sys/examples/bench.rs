//! Live checks + timings for wm-sys on the real desktop.
//! Only touches what it creates: a Notepad it launches, its own PowerShell
//! processes, a temp dir, HKCU\Software\winmcp-test.
//!
//! cargo run -p wm-sys --release --example bench

use std::time::{Duration, Instant};

use wm_core::Rect;
use wm_sys::{apps, fs, process, registry, shell, terminal};

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}
fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}
fn check(ok: &mut bool, name: &str, pass: bool, detail: String) {
    println!("{} {name}: {detail}", if pass { "PASS" } else { "FAIL" });
    *ok &= pass;
}

fn save_screen_png(path: &str, r: Rect) {
    use windows::Win32::Graphics::Gdi::*;
    unsafe {
        let (w, h) = (r.width(), r.height());
        let sdc = GetDC(None);
        let mdc = CreateCompatibleDC(Some(sdc));
        let bmp = CreateCompatibleBitmap(sdc, w, h);
        let old = SelectObject(mdc, bmp.into());
        let _ = BitBlt(mdc, 0, 0, w, h, Some(sdc), r.left, r.top, SRCCOPY);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        GetDIBits(mdc, bmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
        SelectObject(mdc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(None, sdc);
        let rgb: Vec<u8> = buf.chunks(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        let f = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w as u32, h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.write_header().unwrap().write_image_data(&rgb).unwrap();
    }
}

fn main() {
    wm_core::win::init_process();
    let out_dir = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".into());
    let mut ok = true;
    // Warm the background pieces like the server does at startup.
    let t = Instant::now();
    shell::warm_up();
    terminal::warm_up();
    println!("warm_up spawn calls {:.1} ms (blocking spawn of 2 standby shells)", ms(t));

    // ---------------------------------------------------------------- apps index
    let t = Instant::now();
    let a = apps::list_apps().unwrap();
    let cold = ms(t);
    let mut warm = vec![];
    for _ in 0..5 {
        let t = Instant::now();
        let _ = apps::list_apps().unwrap();
        warm.push(ms(t));
    }
    let np = apps::find_app("notepad").unwrap();
    check(&mut ok, "apps index", a.len() > 20 && np.is_some(), format!("{} apps, cold {cold:.0} ms, warm {:.3} ms; notepad -> {:?}", a.len(), median(warm), np));

    // ---------------------------------------------------------------- notepad
    let pre: Vec<isize> = wm_core::win::top_level_hwnds();
    let t = Instant::now();
    let (msg, win) = apps::launch(Some("notepad"), None, &[], None, 8000).unwrap();
    let launch_ms = ms(t);
    println!("launch: {msg} (call {launch_ms:.0} ms)");
    match win {
        Some(w) if !pre.contains(&w.hwnd) && w.process == "notepad" => {
            let h = w.hwnd;
            check(&mut ok, "launch notepad", true, format!("0x{h:X} pid {} title {:?}", w.pid, w.title));
            // switch: minimize ours, then switch back (restore path)
            let m = apps::show(h, "minimize").unwrap();
            let t = Instant::now();
            let s = apps::switch_to(h);
            let sw = ms(t);
            let fg = wm_core::win::foreground_window() == Some(h);
            check(&mut ok, "switch from minimized", s.is_ok() && fg, format!("{m} / {s:?} in {sw:.1} ms"));
            let mut sw_times = vec![];
            for _ in 0..5 {
                let t = Instant::now();
                let _ = apps::switch_to(h);
                sw_times.push(ms(t));
            }
            println!("switch_to (already foreground) median {:.2} ms", median(sw_times));
            // set_rect
            let target = Rect::from_xywh(200, 150, 900, 600);
            let t = Instant::now();
            let r = apps::set_rect(h, target).unwrap();
            let sr = ms(t);
            let fr = wm_core::win::frame_rect(h);
            check(&mut ok, "set_rect frame", fr == target, format!("{r} in {sr:.1} ms; frame {fr:?} window {:?}", wm_core::win::window_rect(h)));
            // maximize then dock right 768 (dock must restore first)
            let t = Instant::now();
            let mx = apps::show(h, "maximize").unwrap();
            println!("{mx} in {:.1} ms", ms(t));
            let mon = wm_core::win::monitor_for_window(h).unwrap();
            let t = Instant::now();
            let d = apps::dock(h, "right", 768).unwrap();
            let dk = ms(t);
            let fr = wm_core::win::frame_rect(h);
            let flush = fr.right == mon.work.right && fr.top == mon.work.top && fr.bottom == mon.work.bottom && fr.width() == 768;
            check(&mut ok, "dock right 768 (visible frame flush)", flush, format!("{d} in {dk:.1} ms; frame {fr:?} work {:?} window {:?}", mon.work, wm_core::win::window_rect(h)));
            std::thread::sleep(Duration::from_millis(250));
            save_screen_png(&format!("{out_dir}/sys-dock-right.png"), Rect::new(mon.work.right - 900, mon.work.top, mon.work.right, mon.work.bottom));
            let t = Instant::now();
            let d2 = apps::dock(h, "left", 768).unwrap();
            let dl = ms(t);
            let fr = wm_core::win::frame_rect(h);
            check(&mut ok, "dock left 768", fr.left == mon.work.left && fr.width() == 768, format!("{d2} in {dl:.1} ms; frame {fr:?}"));
            let t = Instant::now();
            let mx = apps::show(h, "maximize").unwrap();
            let mxm = ms(t);
            let t = Instant::now();
            let rs = apps::show(h, "restore").unwrap();
            let rsm = ms(t);
            check(&mut ok, "maximize/restore", wm_core::win::window_state(h) == wm_core::WinState::Normal, format!("{mx} {mxm:.1} ms / {rs} {rsm:.1} ms"));
            let t = Instant::now();
            let c = apps::show(h, "close").unwrap();
            let cm = ms(t);
            let gone = !wm_core::win::is_window(h);
            check(&mut ok, "close", gone, format!("{c} in {cm:.1} ms"));
            if !gone {
                println!("cleanup: terminating our notepad pid {}", w.pid);
                let _ = process::kill(Some(w.pid), None, true);
            }
        }
        Some(w) => {
            check(&mut ok, "launch notepad", false, format!("matched a window we did not create ({w:?}); window tests skipped"));
        }
        None => check(&mut ok, "launch notepad", false, "no window detected".into()),
    }
    let r = apps::launch(Some("zzqx nonexistent app"), None, &[], None, 100).unwrap().0;
    check(&mut ok, "launch unknown", r == "Zzqx Nonexistent App not found in start menu.", r);

    // ---------------------------------------------------------------- powershell
    std::thread::sleep(Duration::from_millis(1500)); // let the standby finish booting
    let mut rt = vec![];
    for i in 0..5 {
        let t = Instant::now();
        let (o, e, c) = shell::powershell("Get-Date -Format o", 20_000, None).unwrap();
        rt.push(ms(t));
        if i == 0 {
            check(&mut ok, "powershell Get-Date", c == 0 && e.is_empty() && o.len() > 20, format!("{o:?} code {c}"));
        }
        std::thread::sleep(Duration::from_millis(1200)); // next standby boots in the background
    }
    // In-process cost of the command itself, to report our overhead.
    let (o, _, _) = shell::powershell("$s=[Diagnostics.Stopwatch]::StartNew(); $null=Get-Date -Format o; $s.Elapsed.TotalMilliseconds", 20_000, None).unwrap();
    println!("powershell 'Get-Date' warm round trip median {:.1} ms (all {:?}); command itself {o} ms inside PS", median(rt.clone()), rt.iter().map(|x| x.round()).collect::<Vec<_>>());
    let t = Instant::now();
    let (_, e, c) = shell::powershell("Get-Date", 20_000, None).unwrap();
    println!("powershell back-to-back (standby still booting) {:.0} ms code {c} {e}", ms(t));
    let t = Instant::now();
    let r = shell::powershell("Start-Sleep 10", 500, None).unwrap();
    check(&mut ok, "powershell timeout kills tree", r.2 == 1 && r.1.contains("timed out") && ms(t) < 2000.0, format!("{:?} in {:.0} ms", r.1, ms(t)));

    // ---------------------------------------------------------------- terminal
    let t = Instant::now();
    let ready = terminal::wait_ready("bench", 15_000);
    println!("terminal session ready {ready} in {:.0} ms (from warm standby)", ms(t));
    let (o, c, to) = terminal::run("bench", "Set-Location C:\\Windows; $x = 41; $x++", 10_000).unwrap();
    let (o2, c2, _) = terminal::run("bench", "(Get-Location).Path; $x", 10_000).unwrap();
    check(&mut ok, "terminal state persists", o2 == "C:\\Windows\n42" && c == 0 && c2 == 0 && !to, format!("{o:?} -> {o2:?} codes {c},{c2}"));
    let (o3, c3, _) = terminal::run("bench", "Write-Output out1; Write-Error err1; Write-Output out2; cmd /c exit 7", 10_000).unwrap();
    check(&mut ok, "terminal merged streams + exit code", o3.contains("out1") && o3.contains("err1") && o3.find("out1") < o3.find("out2") && c3 == 7, format!("{o3:?} code {c3}"));
    let (o4, c4, _) = terminal::run("bench", "Get-Item C:\\definitely\\missing", 10_000).unwrap();
    check(&mut ok, "terminal error -> code 1", c4 == 1 && o4.contains("does not exist"), format!("code {c4}, {} chars", o4.len()));
    let mut tr = vec![];
    for _ in 0..10 {
        let t = Instant::now();
        let _ = terminal::run("bench", "'hi'", 10_000).unwrap();
        tr.push(ms(t));
    }
    let (o, _, _) = terminal::run("bench", "$s=[Diagnostics.Stopwatch]::StartNew(); $null='hi'; $s.Elapsed.TotalMilliseconds", 10_000).unwrap();
    println!("terminal run 'hi' median {:.2} ms (command itself {o} ms)", median(tr));
    let t = Instant::now();
    let (o, c, to) = terminal::run("bench", "1..5 | ForEach-Object { \"tick $_\"; Start-Sleep -Milliseconds 300 }", 450).unwrap();
    println!("long run: timed_out={to} code={c} after {:.0} ms, partial {o:?}", ms(t));
    let mut rest = String::new();
    for _ in 0..20 {
        let r = terminal::read("bench", 1000).unwrap();
        rest.push_str(&r);
        rest.push('\n');
        if r.contains("[finished") {
            break;
        }
    }
    check(&mut ok, "timeout + read", to && o.contains("tick 1") && rest.contains("tick 5") && rest.contains("[finished, exit code 0]"), format!("read: {:?}", rest.trim()));
    let busy = terminal::run("bench", "'x'", 100);
    println!("run while idle again: {:?}", busy.map(|x| x.0));
    let t = Instant::now();
    let (_, _, to) = terminal::run("bench", "ping -n 30 127.0.0.1", 300).unwrap();
    let i = terminal::interrupt("bench").unwrap();
    let im = ms(t);
    let pings = process::list(Some("ping"), "name", 50).unwrap();
    let after = terminal::run("bench", "'alive'; $x", 5000).unwrap();
    check(&mut ok, "interrupt native command", to && i.starts_with("Interrupted") && after.0 == "alive\n42", format!("{i:?} in {im:.0} ms; state kept {:?}; ping left: {}", after.0, if pings.starts_with("No processes") { "none".to_string() } else { pings.clone() }));
    println!("sessions: {:?}", terminal::list());
    println!("{}", terminal::close("bench").unwrap());

    // ---------------------------------------------------------------- process
    let t = Instant::now();
    let l = process::list(None, "cpu", 5).unwrap();
    let first = ms(t);
    std::thread::sleep(Duration::from_millis(600));
    let t = Instant::now();
    let l2 = process::list(None, "memory", 8).unwrap();
    let second = ms(t);
    println!("process list first {first:.1} ms (double sample), cached-delta {second:.1} ms\n{l}\n{l2}");
    let mut snap = vec![];
    for _ in 0..10 {
        let t = Instant::now();
        let _ = process::list(Some("explorer"), "memory", 20).unwrap();
        snap.push(ms(t));
        std::thread::sleep(Duration::from_millis(250));
    }
    println!("process list (warm, filter) median {:.2} ms", median(snap));
    use std::os::windows::process::CommandExt;
    let child = std::process::Command::new("ping").args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).creation_flags(0x0800_0000).spawn().unwrap();
    let pid = child.id();
    let t = Instant::now();
    let k = process::kill(Some(pid), None, false).unwrap();
    check(&mut ok, "kill own child", k == format!("Terminated: PING.EXE (PID {pid})") || k.starts_with("Terminated: "), format!("{k} in {:.1} ms", ms(t)));
    check(&mut ok, "kill missing pid", process::kill(Some(4_000_000_000), None, false).unwrap().starts_with("No process with PID"), String::new());

    // ---------------------------------------------------------------- registry
    let base = "HKCU:\\Software\\winmcp-test\\bench";
    let mut rs = vec![];
    for i in 0..10 {
        let t = Instant::now();
        let _ = registry::run("set", base, Some(&format!("v{i}")), Some("123"), "DWord").unwrap();
        let _ = registry::run("get", base, Some(&format!("v{i}")), None, "").unwrap();
        rs.push(ms(t) / 2.0);
    }
    let t = Instant::now();
    let l = registry::run("list", base, None, None, "").unwrap();
    let lm = ms(t);
    let t = Instant::now();
    let big = registry::run("list", "HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion", None, None, "").unwrap();
    let bm = ms(t);
    println!("registry set/get median {:.3} ms, list {lm:.3} ms ({} lines), HKLM CurrentVersion list {bm:.2} ms ({} lines)", median(rs), l.lines().count(), big.lines().count());
    println!("{}", registry::run("delete", base, None, None, "").unwrap());
    let w = windows::core::HSTRING::from("Software\\winmcp-test");
    unsafe {
        let _ = windows::Win32::System::Registry::RegDeleteKeyW(windows::Win32::System::Registry::HKEY_CURRENT_USER, &w);
    }
    let gone = registry::run("list", "HKCU:\\Software\\winmcp-test", None, None, "").unwrap();
    check(&mut ok, "registry test key removed", gone.contains("does not exist"), gone);

    // ---------------------------------------------------------------- fs
    let dir = std::env::temp_dir().join(format!("wm-sys-bench-{}", std::process::id()));
    let d = dir.display().to_string();
    let mut ft = vec![];
    for i in 0..20 {
        let p = format!("{d}\\f{i}.txt");
        let t = Instant::now();
        let _ = fs::run("write", &p, None, Some("hello\nworld\n"), None, false, false, false, None, None);
        let _ = fs::run("read", &p, None, None, None, false, false, false, None, None);
        ft.push(ms(t) / 2.0);
    }
    let t = Instant::now();
    let l = fs::run("list", &d, None, None, None, false, false, false, None, None);
    let lt = ms(t);
    let t = Instant::now();
    let s = fs::run("search", "C:\\Windows\\System32\\drivers", None, None, Some("*.sys"), false, false, false, None, None);
    let st = ms(t);
    println!("fs write/read median {:.3} ms, list 20 files {lt:.2} ms ({} lines), search drivers\\*.sys {st:.1} ms ({})", median(ft), l.lines().count(), s.lines().next().unwrap_or(""));
    let rel = fs::run("info", "nonexistent-wmcp-file.txt", None, None, None, false, false, false, None, None);
    check(&mut ok, "fs relative -> Desktop", rel.contains("\\Desktop\\nonexistent-wmcp-file.txt"), rel);
    println!("{}", fs::run("delete", &d, None, None, None, true, false, false, None, None));

    println!("{}", if ok { "ALL PASS" } else { "SOME FAILED" });
}
