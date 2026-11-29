//! Live benchmark on the real desktop. Prints warm medians in ms and writes
//! PNGs to <target>/shots for visual checks.
//!
//!   cargo run -p wm-capture --release --example bench            # timings + shots
//!   cargo run -p wm-capture --release --example bench -- notepad # + hide-a-normal-window test

use std::path::PathBuf;
use std::time::Duration;

use wm_capture::*;
use wm_core::win::{self, EnumOpts};
use wm_core::{Point, Rect, Stopwatch};

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn time<T>(n: usize, mut f: impl FnMut() -> T) -> (f64, T) {
    let mut ts = Vec::with_capacity(n);
    let mut last = None;
    for _ in 0..n {
        let t = Stopwatch::start();
        last = Some(f());
        ts.push(t.ms());
    }
    (median(ts), last.unwrap())
}

fn out_dir() -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".into());
    let d = PathBuf::from(base).join("shots");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn save(name: &str, f: &Frame) {
    let p = out_dir().join(name);
    std::fs::write(&p, encode(f, ImageFormat::Png).unwrap()).unwrap();
    println!("    saved {}", p.display());
}

/// (fraction of pixels differing by > 32 in any channel, mean abs diff) inside `r`.
fn diff(a: &Frame, b: &Frame, r: Rect) -> (f64, f64) {
    let r = r.intersect(&Rect::from_xywh(a.origin.x, a.origin.y, a.width as i32, a.height as i32));
    let (mut n, mut big, mut sum) = (0u64, 0u64, 0u64);
    for y in r.top..r.bottom {
        for x in r.left..r.right {
            let i = (((y - a.origin.y) as u32 * a.width + (x - a.origin.x) as u32) * 4) as usize;
            let d = (0..3).map(|c| (a.bgra[i + c] as i32 - b.bgra[i + c] as i32).unsigned_abs()).max().unwrap();
            n += 1;
            sum += d as u64;
            big += (d > 32) as u64;
        }
    }
    (big as f64 / n.max(1) as f64, sum as f64 / n.max(1) as f64)
}

fn main() {
    win::init_process();
    let notepad = std::env::args().any(|a| a == "notepad");
    let vs = win::virtual_screen();
    println!("virtual screen {vs}, monitors: {:?}", win::monitors().iter().map(|m| (m.rect, m.dpi)).collect::<Vec<_>>());
    let none = HideSpec::default();

    // ---- full-screen capture
    let t = Stopwatch::start();
    let cap = Capturer::new();
    let (f0, _) = cap.capture(vs, &none).unwrap();
    println!("capture full cold (incl. DDA init): {:.1} ms  backend={}", t.ms(), f0.backend);
    let mut ts = Vec::new();
    let mut inner = Vec::new();
    let mut last = None;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(5)); // let new desktop frames arrive
        let t = Stopwatch::start();
        let r = cap.capture(vs, &none).unwrap();
        ts.push(t.ms());
        inner.push(r.1.capture_ms);
        last = Some(r);
    }
    let ms = median(ts);
    let (f, _) = last.unwrap();
    println!("capture full warm: median {ms:.2} ms (inner median {:.2} ms) {}x{} backend={}", median(inner), f.width, f.height, cap.backend_name());
    let (ms, _) = time(30, || cap.capture(vs, &none).unwrap());
    println!("capture full warm back-to-back (mostly cached frame): median {ms:.2} ms");
    let (ms, _) = time(30, || vec![0u8; 1920 * 1080 * 4].iter().step_by(4096).count());
    println!("  (8 MB alloc + touch alone: {ms:.2} ms)");
    let sub = Rect::from_xywh(vs.left + 100, vs.top + 100, 800, 600);
    let (ms, _) = time(30, || cap.capture(sub, &none).unwrap());
    println!("capture 800x600 sub-rect warm: median {ms:.2} ms");
    let span = Rect::new(vs.left - 100, vs.top - 50, vs.left + 300, vs.top + 200);
    let (fs, _) = cap.capture(span, &none).unwrap();
    let black = fs.bgra[..4].to_vec();
    println!("capture partly off-screen rect {span}: corner pixel {black:?} (expect [0,0,0,255])");
    save("plain.png", &f);

    // ---- encode
    let (ms, png) = time(15, || encode(&f, ImageFormat::Png).unwrap());
    println!("PNG encode {}x{}: median {ms:.2} ms, {} KB", f.width, f.height, png.len() / 1024);
    let (ms, jpg) = time(15, || encode(&f, ImageFormat::Jpeg(80)).unwrap());
    println!("JPEG q80 encode: median {ms:.2} ms, {} KB", jpg.len() / 1024);

    // ---- fit 4K -> 1080p (synthetic)
    let (w4, h4) = (3840u32, 2160u32);
    let mut big = vec![0u8; (w4 * h4 * 4) as usize];
    for (i, p) in big.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i as u32 % w4, i as u32 / w4);
        p.copy_from_slice(&[(x / 15) as u8, (y / 9) as u8, ((x ^ y) & 255) as u8, 255]);
    }
    let src = Frame { width: w4, height: h4, bgra: big, origin: Point::new(0, 0), backend: "synthetic".into() };
    let (ms, small) = time(10, || fit(src.clone(), 1920, 1080, 1.0));
    let (ms_clone, _) = time(10, || src.clone());
    println!("fit 4K->1080p: median {:.2} ms (excl. {:.2} ms input clone) -> {}x{}", ms - ms_clone, ms_clone, small.width, small.height);

    // ---- annotate
    let mut af = f.clone();
    let boxes: Vec<(Rect, u32)> = (0..60).map(|i| (Rect::from_xywh(40 + (i % 10) * 180, 60 + (i / 10) * 150, 150, 90), i as u32 + 1)).collect();
    let ann = Annotation { boxes, cursor: Some(win::cursor_pos()), grid: Some((4, 3)) };
    let (ms, _) = time(10, || annotate(&mut af.clone(), &ann, 1.0));
    annotate(&mut af, &ann, 1.0);
    println!("annotate 60 boxes + cursor + grid: median {ms:.2} ms");
    save("annotated.png", &af);

    // ---- hide claude
    let claude = HideSpec { processes: vec!["claude".into()], hwnds: vec![] };
    let t = Stopwatch::start();
    let (h0, i0) = cap.capture(vs, &claude).unwrap();
    println!("hide-claude cold: {:.1} ms  backend={}  hidden rects={:?}", t.ms(), h0.backend, i0.hidden);
    let (ms, (hf, hi)) = time(15, || cap.capture(vs, &claude).unwrap());
    println!(
        "hide-claude warm: median {ms:.2} ms (capture {:.2} + compose {:.2})  backend={}  {}",
        hi.capture_ms,
        hi.compose_ms,
        hf.backend,
        cap.wgc_status()
    );
    save("hide_claude.png", &hf);

    // ---- single windows
    let wins = win::enum_windows(EnumOpts::default());
    let mut picks: Vec<_> = wins.iter().filter(|w| w.state != wm_core::WinState::Minimized).take(6).cloned().collect();
    if let Some(tb) = win::top_level_hwnds().into_iter().find(|&h| win::window_class(h) == "Shell_TrayWnd") {
        picks.push(win::window_info(tb, 0));
    }
    for w in &picks {
        let t = Stopwatch::start();
        match cap.capture_window(w.hwnd) {
            Ok((f1, _)) => {
                let cold = t.ms();
                let (ms, (fw, _)) = time(10, || cap.capture_window(w.hwnd).unwrap());
                println!(
                    "window {:#x} {:?} [{}] {}x{}: cold {cold:.1} ms, warm median {ms:.2} ms, backend={}",
                    w.hwnd,
                    wm_core::text::one_line(&w.title, 40),
                    w.process,
                    fw.width,
                    fw.height,
                    fw.backend
                );
                save(&format!("win_{}_{:x}.png", w.process, w.hwnd), &f1);
            }
            Err(e) => println!("window {:#x} [{}]: error {e}", w.hwnd, w.process),
        }
    }
    if let Some(m) = wins.iter().find(|w| w.state == wm_core::WinState::Minimized) {
        println!("minimized {:#x} [{}] -> {:?}", m.hwnd, m.process, cap.capture_window(m.hwnd).err().map(|e| e.to_string()));
    }

    if notepad {
        notepad_test(&cap, vs);
    }
}

/// Open our own notepad window over the desktop, capture with it hidden by
/// HWND, compare with a capture taken before it opened, close it.
fn notepad_test(cap: &Capturer, vs: Rect) {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
    let none = HideSpec::default();
    let before_set: Vec<isize> = win::top_level_hwnds();
    let (before, _) = cap.capture(vs, &none).unwrap();
    let mut child = std::process::Command::new("notepad.exe").spawn().unwrap();
    let mut np = None;
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(50));
        np = win::top_level_hwnds().into_iter().find(|h| {
            !before_set.contains(h) && win::window_class(*h) == "Notepad" && unsafe {
                windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(win::hwnd(*h)).as_bool()
            }
        });
        if np.is_some() {
            break;
        }
    }
    let Some(h) = np else {
        println!("notepad window not found");
        let _ = child.kill();
        return;
    };
    std::thread::sleep(Duration::from_millis(600)); // let it finish painting
    let fr = win::frame_rect(h);
    let spec = HideSpec { processes: vec![], hwnds: vec![h] };
    let (with, _) = cap.capture(vs, &none).unwrap();
    let _ = cap.capture(vs, &spec).unwrap();
    let (ms, (hid, info)) = time(10, || cap.capture(vs, &spec).unwrap());
    let (ms_w, (fw, _)) = time(10, || cap.capture_window(h).unwrap());
    println!("notepad {h:#x} frame {fr}: hide warm median {ms:.2} ms, backend={}, hidden={:?}", hid.backend, info.hidden);
    println!("notepad capture_window warm median {ms_w:.2} ms backend={} {}x{}", fw.backend, fw.width, fw.height);
    if let Some(c) = win::claude_windows().first() {
        let t = Stopwatch::start();
        let (cf, _) = cap.capture_window(c.hwnd).unwrap();
        let cold = t.ms();
        let (ms_c, _) = time(10, || cap.capture_window(c.hwnd).unwrap());
        println!("claude window occluded by notepad: cold {cold:.1} ms, warm median {ms_c:.2} ms, backend={}", cf.backend);
        save("claude_occluded.png", &cf);
    }
    let (a, m) = diff(&before, &with, fr);
    let (b, n) = diff(&before, &hid, fr);
    let band = Rect::new(fr.left - 60, fr.top - 60, fr.right + 60, fr.bottom + 60);
    let (_, sm) = diff(&before, &with, Rect::new(fr.left, fr.bottom + 8, fr.right, fr.bottom + 60));
    let (_, sh) = diff(&before, &hid, Rect::new(fr.left, fr.bottom + 8, fr.right, fr.bottom + 60));
    println!("  shadow band below frame: mean diff shown {sm:.2} -> hidden {sh:.2}; frame+60px: {:?}", diff(&before, &hid, band));
    println!("  diff vs before-open inside notepad frame: shown {:.1}% (mean {m:.1}) -> hidden {:.2}% (mean {n:.2})", a * 100.0, b * 100.0);
    save("notepad_before.png", &before);
    save("notepad_shown.png", &with);
    save("notepad_hidden.png", &hid);
    save("notepad_window.png", &fw);
    unsafe {
        let _ = PostMessageW(Some(win::hwnd(h)), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    std::thread::sleep(Duration::from_millis(300));
    println!("  notepad closed: {}", !win::is_window(h));
    let _ = child.wait_timeout_kill();
}

trait WaitKill {
    fn wait_timeout_kill(&mut self) -> std::io::Result<()>;
}
impl WaitKill for std::process::Child {
    fn wait_timeout_kill(&mut self) -> std::io::Result<()> {
        for _ in 0..20 {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.kill()
    }
}
