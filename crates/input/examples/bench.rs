//! Live test + timings for wm-input on the real desktop, using ONLY a window
//! this process creates (topmost, multi-line EDIT). Every keyboard step goes
//! through a gate that refuses to inject unless our window is foreground.
//!
//! cargo run -p wm-input --release --example bench

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{EM_GETFIRSTVISIBLELINE, EM_GETSEL, EM_POSFROMCHAR, EM_SETSEL};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, w};
use wm_core::{Gate, GateError, HoldKind, Point, PointerEvent};
use wm_input::{Button, clipboard};

#[derive(Clone, Copy)]
struct Wins {
    top: isize,
    edit: isize,
}

struct FgGate(isize);
impl Gate for FgGate {
    fn checkpoint(&self) -> Result<(), GateError> {
        let fg = wm_core::win::foreground_window();
        if fg == Some(self.0) {
            Ok(())
        } else {
            Err(GateError { code: "CONTROL_UNAVAILABLE".into(), json: format!("{{\"code\":\"NOT_OUR_WINDOW\",\"fg\":{fg:?}}}") })
        }
    }
    fn record_step(&self) {}
    fn hold_begin(&self, _: &'static str, _: HoldKind) -> Result<(), GateError> {
        Ok(())
    }
    fn hold_end(&self, _: &'static str) -> bool {
        true
    }
    fn pointer(&self, _: PointerEvent) {}
}

/// Pointer-only gate (clicks before our window is foreground).
struct PtrGate;
impl Gate for PtrGate {
    fn checkpoint(&self) -> Result<(), GateError> {
        Ok(())
    }
    fn record_step(&self) {}
    fn hold_begin(&self, _: &'static str, _: HoldKind) -> Result<(), GateError> {
        Ok(())
    }
    fn hold_end(&self, _: &'static str) -> bool {
        true
    }
    fn pointer(&self, _: PointerEvent) {}
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match m {
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(h, m, wp, lp),
        }
    }
}

fn spawn_window() -> Wins {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("WinMcpInputBench"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap(),
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let top = CreateWindowExW(
            WS_EX_TOPMOST,
            w!("WinMcpInputBench"),
            w!("wm-input bench (test window)"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            120,
            120,
            900,
            560,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap();
        let mut rc = RECT::default();
        let _ = GetClientRect(top, &mut rc);
        let style = WS_CHILD | WS_VISIBLE | WS_VSCROLL | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32);
        let edit = CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            style,
            0,
            0,
            rc.right,
            rc.bottom,
            Some(top),
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap();
        // Readable font for the PNG (Microsoft YaHei UI covers CJK).
        let font = CreateFontW(-28, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Microsoft YaHei UI"));
        SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        let _ = ShowWindow(top, SW_SHOW);
        let _ = UpdateWindow(top);
        tx.send(Wins { top: top.0 as isize, edit: edit.0 as isize }).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // Classic (comctl v5) EDIT has no Ctrl+A; emulate it like apps do.
            if msg.message == WM_KEYDOWN && msg.wParam.0 == 0x41
                && windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0
            {
                SendMessageW(edit, EM_SETSEL_MSG, Some(WPARAM(0)), Some(LPARAM(-1)));
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    rx.recv().unwrap()
}

fn h(x: isize) -> HWND {
    HWND(x as *mut _)
}

fn edit_text(e: isize) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h(e));
        let mut buf = vec![0u16; n as usize + 1];
        let k = GetWindowTextW(h(e), &mut buf);
        String::from_utf16_lossy(&buf[..k.max(0) as usize])
    }
}

fn set_text(e: isize, s: &str) {
    let w = wm_core::text::wide(s);
    unsafe {
        SendMessageW(h(e), WM_SETTEXT, None, Some(LPARAM(w.as_ptr() as isize)));
    }
}

fn get_sel(e: isize) -> (u32, u32) {
    let (mut a, mut b) = (0u32, 0u32);
    unsafe {
        SendMessageW(h(e), EM_GETSEL, Some(WPARAM(&mut a as *mut _ as usize)), Some(LPARAM(&mut b as *mut _ as isize)));
    }
    (a, b)
}

fn char_pos(e: isize, idx: usize) -> Point {
    unsafe {
        let r = SendMessageW(h(e), EM_POSFROMCHAR, Some(WPARAM(idx)), None).0 as u32;
        let mut p = POINT { x: (r & 0xFFFF) as i16 as i32, y: ((r >> 16) & 0xFFFF) as i16 as i32 };
        let _ = ClientToScreen(h(e), &mut p);
        Point::new(p.x, p.y)
    }
}

/// Poll until `f` is true (or timeout); returns ms waited.
fn wait_for(timeout_ms: u64, mut f: impl FnMut() -> bool) -> Option<f64> {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(timeout_ms) {
        if f() {
            return Some(t.elapsed().as_secs_f64() * 1000.0);
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    None
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn save_png(hwnd: isize, path: &str) {
    unsafe {
        let r = wm_core::win::window_rect(hwnd);
        let (w, hh) = (r.width(), r.height());
        let sdc = GetDC(None);
        let mdc = CreateCompatibleDC(Some(sdc));
        let bmp = CreateCompatibleBitmap(sdc, w, hh);
        let old = SelectObject(mdc, bmp.into());
        let _ = BitBlt(mdc, 0, 0, w, hh, Some(sdc), r.left, r.top, SRCCOPY);
        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -hh;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let mut buf = vec![0u8; (w * hh * 4) as usize];
        GetDIBits(mdc, bmp, 0, hh as u32, Some(buf.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
        SelectObject(mdc, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mdc);
        ReleaseDC(None, sdc);
        let mut rgb = Vec::with_capacity((w * hh * 3) as usize);
        for px in buf.chunks(4) {
            rgb.extend_from_slice(&[px[2], px[1], px[0]]);
        }
        let f = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(f), w as u32, hh as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.write_header().unwrap().write_image_data(&rgb).unwrap();
    }
}

fn check(name: &str, ok: bool, detail: String) -> bool {
    println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
    ok
}

fn main() {
    wm_core::win::init_process();
    let out_dir = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".into());
    let cursor0 = wm_core::win::cursor_pos();
    let clip0 = clipboard::describe().ok();
    println!("clipboard before: {:?}", clip0.as_ref().map(|(t, n)| (t.as_ref().map(|t| t.chars().count()), *n)));
    let wins = spawn_window();
    std::thread::sleep(Duration::from_millis(150));
    let mut all_ok = true;
    let er = wm_core::win::window_rect(wins.edit);
    let center = Point::new(er.left + er.width() / 2, er.top + er.height() / 2);
    let probe = unsafe { WindowFromPoint(POINT { x: center.x, y: center.y }) };
    if probe.0 as isize != wins.edit {
        println!("ABORT: our edit is not under {center} (found {:?}); not clicking", probe.0);
        unsafe { let _ = PostMessageW(Some(h(wins.top)), WM_CLOSE, WPARAM(0), LPARAM(0)); }
        return;
    }
    // Click into our window to make it foreground (the click lands on our EDIT).
    let t = Instant::now();
    wm_input::click(&PtrGate, center, Button::Left, 1, &[]).unwrap();
    let click_first = ms(t);
    let fg_ms = wait_for(1000, || wm_core::win::foreground_window() == Some(wins.top));
    if fg_ms.is_none() {
        println!("ABORT: our window did not become foreground; no keys sent");
        unsafe { let _ = PostMessageW(Some(h(wins.top)), WM_CLOSE, WPARAM(0), LPARAM(0)); }
        return;
    }
    println!("first click {click_first:.2} ms, foreground after {:.1} ms", fg_ms.unwrap());
    let g = FgGate(wins.top);

    // 1. Mixed text: ASCII + Chinese + emoji (surrogates, skin-tone modifier) + newlines + tab.
    let text = "Hello, world! 123\nTab\there\n中文测试：你好世界\nEmoji 😀👍🏽 🚀 done";
    let expected = text.replace('\n', "\r\n");
    let t = Instant::now();
    wm_input::type_text(&g, text).unwrap();
    let call = ms(t);
    let seen = wait_for(2000, || edit_text(wins.edit) == expected);
    all_ok &= check(
        "type mixed",
        seen.is_some(),
        format!("{} chars, call {call:.2} ms, visible after {:.1} ms; got {:?}", text.chars().count(), seen.unwrap_or(-1.0), edit_text(wins.edit)),
    );
    save_png(wins.top, &format!("{out_dir}/input-typed.png"));

    // 2. ctrl+a then replacement.
    let t = Instant::now();
    wm_input::press_keys(&g, "ctrl+a", 1).unwrap();
    let pk = ms(t);
    wm_input::type_text(&g, "replaced").unwrap();
    let seen = wait_for(2000, || edit_text(wins.edit) == "replaced");
    all_ok &= check("ctrl+a + replace", seen.is_some(), format!("press_keys {pk:.2} ms, got {:?}", edit_text(wins.edit)));

    // 3. Extended keys: ctrl+end, shift+home selects the line; shift+left extends.
    set_text(wins.edit, "line one\r\nline two");
    wm_input::press_keys(&g, "ctrl+end", 1).unwrap();
    wm_input::press_keys(&g, "shift+home", 1).unwrap();
    let ok = wait_for(1000, || get_sel(wins.edit) == (10, 18)).is_some();
    all_ok &= check("extended keys (ctrl+end, shift+home)", ok, format!("sel {:?} (want (10,18))", get_sel(wins.edit)));
    wm_input::press_keys(&g, "end", 1).unwrap();
    wm_input::press_keys(&g, "shift+left", 3).unwrap();
    let ok = wait_for(1000, || get_sel(wins.edit) == (15, 18)).is_some();
    all_ok &= check("shift+left x3", ok, format!("sel {:?} (want (15,18))", get_sel(wins.edit)));

    // 4. 100-char typing timing.
    let hundred: String = (0..100).map(|i| (b'a' + (i % 26) as u8) as char).collect();
    let mut calls = vec![];
    let mut vis = vec![];
    for _ in 0..5 {
        set_text(wins.edit, "");
        let t = Instant::now();
        wm_input::type_text(&g, &hundred).unwrap();
        calls.push(ms(t));
        let s = wait_for(3000, || edit_text(wins.edit) == hundred);
        vis.push(s.map(|x| x + calls.last().unwrap()).unwrap_or(f64::NAN));
        all_ok &= s.is_some();
    }
    println!("type 100 chars: call median {:.2} ms (all {:?}), visible in edit median {:.1} ms", median(calls.clone()), calls.iter().map(|x| (x * 100.0).round() / 100.0).collect::<Vec<_>>(), median(vis));

    // 5. paste_text with clipboard restore.
    set_text(wins.edit, "start:");
    wm_input::press_keys(&g, "ctrl+end", 1).unwrap();
    let paste = "pasted 粘贴 ✓ 🎉";
    let t = Instant::now();
    wm_input::paste_text(&g, paste).unwrap();
    let pcall = ms(t);
    let want = format!("start:{paste}");
    let seen = wait_for(2000, || edit_text(wins.edit) == want);
    all_ok &= check("paste_text", seen.is_some(), format!("call {pcall:.2} ms, visible after {:.1} ms, got {:?}", seen.unwrap_or(-1.0), edit_text(wins.edit)));
    std::thread::sleep(Duration::from_millis(500)); // background restore (400 ms)
    let clip_now = clipboard::describe().ok();
    all_ok &= check("clipboard restored", clip_now == clip0, format!("{:?}", clip_now.as_ref().map(|(t, n)| (t.as_ref().map(|t| t.chars().count()), *n))));

    // 6. Scroll: 200 lines, wheel down 5 notches, then up.
    let many: String = (0..200).map(|i| format!("row {i}\r\n")).collect();
    set_text(wins.edit, &many);
    unsafe { SendMessageW(h(wins.edit), EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(0))); SendMessageW(h(wins.edit), EM_SCROLLCARET_MSG, None, None); }
    let first0 = unsafe { SendMessageW(h(wins.edit), EM_GETFIRSTVISIBLELINE, None, None).0 };
    let t = Instant::now();
    wm_input::scroll(&g, Some(center), "down", 5).unwrap();
    let sc = ms(t);
    let ok = wait_for(1000, || unsafe { SendMessageW(h(wins.edit), EM_GETFIRSTVISIBLELINE, None, None).0 } > first0).is_some();
    let first1 = unsafe { SendMessageW(h(wins.edit), EM_GETFIRSTVISIBLELINE, None, None).0 };
    all_ok &= check("scroll down 5", ok, format!("call {sc:.2} ms, first visible line {first0} -> {first1}"));
    wm_input::scroll(&g, Some(center), "up", 5).unwrap();
    let ok = wait_for(1000, || unsafe { SendMessageW(h(wins.edit), EM_GETFIRSTVISIBLELINE, None, None).0 } < first1).is_some();
    all_ok &= check("scroll up 5", ok, format!("first visible line -> {}", unsafe { SendMessageW(h(wins.edit), EM_GETFIRSTVISIBLELINE, None, None).0 }));

    // 7. Double click on "beta" selects the word.
    set_text(wins.edit, "alpha beta gamma");
    std::thread::sleep(Duration::from_millis(30));
    let a = char_pos(wins.edit, 7);
    let p = Point::new(a.x + 2, a.y + 14);
    let t = Instant::now();
    wm_input::click(&g, p, Button::Left, 2, &[]).unwrap();
    let dc = ms(t);
    let ok = wait_for(1000, || matches!(get_sel(wins.edit), (6, 10) | (6, 11))).is_some();
    all_ok &= check("double click selects word", ok, format!("call {dc:.2} ms at {p}, sel {:?} (dbl-click time {} ms)", get_sel(wins.edit), unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() }));
    std::thread::sleep(Duration::from_millis(600)); // let the double-click window expire

    // 8. Drag-select "alpha beta" (button held, interpolated moves).
    let s0 = char_pos(wins.edit, 0);
    let s1 = char_pos(wins.edit, 10);
    let (from, to) = (Point::new(s0.x + 1, s0.y + 14), Point::new(s1.x, s1.y + 14));
    let t = Instant::now();
    wm_input::drag(&g, from, to, None).unwrap();
    let dr = ms(t);
    let ok = wait_for(1000, || get_sel(wins.edit) == (0, 10)).is_some();
    all_ok &= check("drag select", ok, format!("call {dr:.1} ms {from}->{to}, sel {:?} (want (0,10))", get_sel(wins.edit)));
    save_png(wins.top, &format!("{out_dir}/input-drag.png"));
    std::thread::sleep(Duration::from_millis(600));

    // 9. Timings: click / move / press_keys / scroll (warm medians).
    let pa = Point::new(center.x - 120, center.y);
    let pb = Point::new(center.x + 120, center.y);
    let mut c = vec![];
    for i in 0..12 {
        let t = Instant::now();
        wm_input::click(&g, if i % 2 == 0 { pa } else { pb }, Button::Left, 1, &[]).unwrap();
        c.push(ms(t));
    }
    let mut m = vec![];
    for i in 0..20 {
        let t = Instant::now();
        wm_input::move_to(&g, Point::new(center.x + i * 5, center.y)).unwrap();
        m.push(ms(t));
    }
    let mut k = vec![];
    for _ in 0..20 {
        let t = Instant::now();
        wm_input::press_keys(&g, "end", 1).unwrap();
        k.push(ms(t));
    }
    let mut s = vec![];
    for _ in 0..10 {
        let t = Instant::now();
        wm_input::scroll(&g, None, "down", 3).unwrap();
        s.push(ms(t));
    }
    let mut pk = vec![];
    for _ in 0..200 {
        let t = Instant::now();
        let _ = wm_input::parse_keys("ctrl+shift+pgdn").unwrap();
        pk.push(ms(t));
    }
    println!("click median {:.3} ms | move {:.3} ms | press_keys {:.3} ms | scroll x3 {:.3} ms | parse_keys {:.4} ms",
        median(c), median(m), median(k), median(s), median(pk));
    let mut cg = vec![];
    for _ in 0..10 {
        let t = Instant::now();
        let _ = clipboard::get_text();
        cg.push(ms(t));
    }
    println!("clipboard get median {:.3} ms", median(cg));

    // 10. Gate refusal: steal nothing, just prove the guard works with a
    // gate bound to a non-foreground hwnd.
    let refused = wm_input::type_text(&FgGate(wins.edit), "x").is_err();
    all_ok &= check("gate refuses when not foreground", refused, String::new());

    unsafe {
        let _ = PostMessageW(Some(h(wins.top)), WM_CLOSE, WPARAM(0), LPARAM(0));
        let _ = SetCursorPos(cursor0.x, cursor0.y);
    }
    std::thread::sleep(Duration::from_millis(100));
    clipboard::flush_pending_restore();
    let gone = !wm_core::win::is_window(wins.top);
    all_ok &= check("window destroyed", gone, String::new());
    println!("{}", if all_ok { "ALL PASS" } else { "SOME FAILED" });
    let _ = BOOL(0);
}

const EM_SCROLLCARET_MSG: u32 = 0x00B7;
const EM_SETSEL_MSG: u32 = 0x00B1;
