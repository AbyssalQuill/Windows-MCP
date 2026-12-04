//! ~6 s live demo on the real desktop with block_input=false: border fade-in,
//! AI arrow glides (pointer events only, no real input), click ripples, two
//! capture pulses, a simulated takeover-pending blip, then release.
//! Verifies the overlay windows (visible, topmost, layered/click-through,
//! excluded from capture) and prints timings.
//!   cargo run -p wm-control --release --example live_demo
//! With WMCP_OVERLAY_CAPTURABLE=1 the overlay is left capturable and frames
//! are saved to <target>/live/ for visual inspection.

use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use wm_control::{ControlConfig, Controller, SimInput};
use wm_core::{Point, PointerEvent};

fn grab(x: i32, y: i32, w: i32, h: i32) -> Vec<u8> {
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
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        let old = SelectObject(mem, bmp.into());
        let _ = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY);
        let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
        let rgb: Vec<u8> = px.chunks(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        rgb
    }
}

fn save(name: &str, w: i32, h: i32, rgb: &[u8]) {
    let d = std::env::var("CARGO_TARGET_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| "target".into()).join("live");
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join(name);
    let mut e = png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(&p).unwrap()), w as u32, h as u32);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header().unwrap().write_image_data(rgb).unwrap();
    println!("  saved {}", p.display());
}

fn diff(a: &[u8], b: &[u8]) -> f64 {
    a.iter().zip(b).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as f64).sum::<f64>() / a.len().max(1) as f64
}

fn check_windows(ctl: &Controller, label: &str) {
    let d = ctl.diagnostics();
    let z = wm_core::win::top_level_hwnds();
    let claude_z = wm_core::win::claude_windows().iter().filter_map(|w| z.iter().position(|h| *h == w.hwnd)).min();
    let (mut vis, mut top, mut style_ok, mut aff_ok, mut above) = (0, 0, 0, 0, 0);
    for &h in &d.overlay_hwnds {
        let hw = HWND(h as *mut _);
        let ex = unsafe { GetWindowLongPtrW(hw, GWL_EXSTYLE) } as u32;
        let want = (WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0;
        let mut a = 0u32;
        let _ = unsafe { GetWindowDisplayAffinity(hw, &mut a) };
        if unsafe { IsWindowVisible(hw) }.as_bool() {
            vis += 1;
            if claude_z.is_none_or(|c| z.iter().position(|x| *x == h).is_some_and(|i| i < c)) {
                above += 1;
            }
        }
        top += (ex & WS_EX_TOPMOST.0 != 0) as u32;
        style_ok += (ex & want == want) as u32;
        aff_ok += (a == WDA_EXCLUDEFROMCAPTURE.0) as u32;
    }
    println!(
        "  [{label}] overlay windows {}: visible {vis}, above Claude in z-order {above}, topmost {top}, layered+transparent+toolwindow+noactivate {style_ok}, WDA_EXCLUDEFROMCAPTURE {aff_ok}",
        d.overlay_hwnds.len()
    );
}

fn main() {
    wm_core::win::init_process();
    let capturable = wm_core::util::env_bool("WMCP_OVERLAY_CAPTURABLE", false);
    let t = Instant::now();
    let ctl = Controller::start(ControlConfig { block_input: false, ..ControlConfig::default() });
    println!("start: {:.2} ms, status {:?}", t.elapsed().as_secs_f64() * 1e3, ctl.status());
    ctl.subscribe(Box::new(|e| println!("  event {} -> {}", e.event, e.status.state)));
    let t = Instant::now();
    let aff = ctl.affinity_ok();
    let d = ctl.diagnostics();
    let o = d.overlay.clone().unwrap_or_default();
    println!(
        "affinity_ok={aff} (waited {:.1} ms) build {:.2} ms, self-test {:.1} ms: {}",
        t.elapsed().as_secs_f64() * 1e3,
        o.build_ms,
        o.selftest_ms,
        o.affinity_detail
    );
    let vs = wm_core::win::virtual_screen();
    let before = grab(0, 0, 400, 60);

    let t = Instant::now();
    let deadline = t + Duration::from_secs(10);
    let tok = loop {
        match ctl.begin_call("demo") {
            Ok(token) => break token,
            Err(e) if Instant::now() < deadline
                && matches!(e.code.as_str(), "PHYSICAL_INPUT_HELD" | "USER_CONTROL") =>
            {
                sleep(Duration::from_millis(150));
            }
            Err(e) => {
                eprintln!("begin_call failed: {e}");
                ctl.shutdown();
                std::process::exit(1);
            }
        }
    };
    println!("begin_call (first lease, border shown): {:.2} ms", t.elapsed().as_secs_f64() * 1e3);
    let gate = ctl.gate(&tok);
    let c = vs.center();
    let p = |dx: i32, dy: i32| Point::new(c.x + dx, c.y + dy);
    let t0 = Instant::now();
    let at = |ms: u64| {
        let target = Duration::from_millis(ms);
        let e = t0.elapsed();
        if target > e {
            sleep(target - e);
        }
    };
    at(250);
    check_windows(&ctl, "lease");
    let during = grab(0, 0, 400, 60);
    println!("  capture of the top-left border region vs before: mean |diff| {:.2} (0 = excluded from capture)", diff(&before, &during));
    if capturable {
        save("rest_full.png", vs.width(), vs.height(), &grab(vs.left, vs.top, vs.width(), vs.height()));
    }
    gate.pointer(PointerEvent::Move(p(-260, -120)));
    at(700);
    gate.pointer(PointerEvent::Click { p: p(290, -160), button: 0, count: 1 });
    at(1300);
    ctl.capture_pulse();
    at(1385);
    if capturable {
        save("pulse_corner.png", 480, 300, &grab(0, 0, 480, 300));
    }
    at(1800);
    gate.pointer(PointerEvent::Click { p: p(220, 180), button: 0, count: 2 });
    at(1990);
    if capturable {
        let q = p(220, 180);
        save("arrow_ripple.png", 160, 160, &grab(q.x - 60, q.y - 60, 160, 160));
    }
    at(2600);
    gate.pointer(PointerEvent::Drag { from: p(-200, 100), to: p(20, 20), ms: 400 });
    at(3200);
    ctl.capture_pulse();
    at(3700);
    // A physical mouse nudge (simulated through the hook decision code):
    // AI -> takeover_pending (coral, arrow hidden) -> back to AI after 0.3 s.
    ctl.simulate(SimInput::Move { x: c.x, y: c.y });
    at(3720);
    println!("  after simulated nudge: {:?}", ctl.status());
    at(3860);
    if capturable {
        save("pending_corner.png", 480, 300, &grab(0, 0, 480, 300));
    }
    at(4300);
    println!("  after settle: {:?}", ctl.status());
    // The pending->ai transition made a new generation: start a new call.
    ctl.end_call(tok);
    match ctl.begin_call("demo2") {
        Ok(tok2) => {
            let g2 = ctl.gate(&tok2);
            g2.pointer(PointerEvent::Click { p: p(0, 0), button: 0, count: 1 });
            at(5000);
            ctl.end_call(tok2);
        }
        Err(e) => println!("  second call refused: {e}"),
    }
    let t = Instant::now();
    ctl.release();
    println!("release: {:.3} ms -> {:?}", t.elapsed().as_secs_f64() * 1e3, ctl.status());
    sleep(Duration::from_millis(400));
    check_windows(&ctl, "after release");
    let o = ctl.diagnostics().overlay.unwrap_or_default();
    println!(
        "overlay frames {} CPU/frame median {:.3} ms p95 {:.3} ms max {:.3} ms (avg compose {:.3} ms, avg strip upload {:.3} ms); show {:.2} ms",
        o.frames, o.frame_median_ms, o.frame_p95_ms, o.frame_max_ms,
        o.compose_total_ms / o.frames.max(1) as f64, o.upload_total_ms / o.frames.max(1) as f64, o.show_ms
    );
    println!("  ULW alpha-only avg {:.3} ms, content push avg {:.3} ms ({} px avg)", o.ulw_alpha_avg_ms, o.ulw_push_avg_ms, o.ulw_push_avg_px);
    let t = Instant::now();
    ctl.shutdown();
    println!("shutdown: {:.1} ms; total demo {:.2} s", t.elapsed().as_secs_f64() * 1e3, t0.elapsed().as_secs_f64());
}
