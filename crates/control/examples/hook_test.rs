//! Live hook test with block_input=true (physical input suppressed for at
//! most ~2 s in total, watchdog running, everything fails open).
//! Injected events must pass the hooks: a probe LL hook installed *before*
//! the controller (so it sits after it in the chain) counts them. Physical
//! input is simulated through the real hook decision code (Controller::simulate).
//!   cargo run -p wm-control --release --example hook_test

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::*};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use wm_control::{ControlConfig, Controller, SimInput};
use wm_core::HoldKind;

const TEST_TAG: usize = 0x5445_5354; // "TEST"
const VK_UNASSIGNED: u16 = 0x88; // reserved/unassigned VK: no application reacts to it

static PROBE_MOUSE: AtomicUsize = AtomicUsize::new(0);
static PROBE_KEY: AtomicUsize = AtomicUsize::new(0);
static PROBE_RELEASE: AtomicUsize = AtomicUsize::new(0);
static PROBE_TID: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn probe_mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) }.dwExtraInfo == TEST_TAG {
        PROBE_MOUSE.fetch_add(1, Relaxed);
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn probe_key(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
        if k.dwExtraInfo == TEST_TAG {
            PROBE_KEY.fetch_add(1, Relaxed);
        }
        if k.dwExtraInfo == wm_input::INJECT_TAG && k.vkCode == VK_UNASSIGNED as u32 && k.flags.0 & 0x80 != 0 {
            PROBE_RELEASE.fetch_add(1, Relaxed);
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

fn start_probe() -> std::thread::JoinHandle<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || unsafe {
        PROBE_TID.store(GetCurrentThreadId(), Release);
        let m = SetWindowsHookExW(WH_MOUSE_LL, Some(probe_mouse), None, 0).unwrap();
        let k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(probe_key), None, 0).unwrap();
        tx.send(()).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
        let _ = UnhookWindowsHookEx(m);
        let _ = UnhookWindowsHookEx(k);
    });
    rx.recv().unwrap();
    t
}

/// Harmless injected input: absolute moves to where the cursor already is
/// (Windows drops zero-distance relative moves before the hooks) and
/// key-ups of an unassigned virtual key, tagged so the probe can count them.
fn inject(n: usize) {
    let c = wm_core::win::cursor_pos();
    let (nx, ny) = wm_input::normalize(c, wm_core::win::virtual_screen());
    let mut ev = Vec::new();
    for _ in 0..n {
        ev.push(INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: TEST_TAG,
                },
            },
        });
        ev.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: VIRTUAL_KEY(VK_UNASSIGNED), wScan: 0, dwFlags: KEYEVENTF_KEYUP, time: 0, dwExtraInfo: TEST_TAG },
            },
        });
    }
    unsafe { SendInput(&ev, std::mem::size_of::<INPUT>() as i32) };
}

fn wait_until(ms: u64, f: impl Fn() -> bool) -> Option<f64> {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(ms) {
        if f() {
            return Some(t.elapsed().as_secs_f64() * 1e3);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
}

fn median_ns(n: usize, mut f: impl FnMut()) -> f64 {
    let mut v: Vec<f64> = (0..15)
        .map(|_| {
            let t = Instant::now();
            for _ in 0..n {
                f();
            }
            t.elapsed().as_secs_f64() * 1e9 / n as f64
        })
        .collect();
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

struct Sup {
    since: Option<Instant>,
    total: Duration,
}
impl Sup {
    fn track(&mut self, ctl: &Controller) {
        let on = ctl.diagnostics().suppressing;
        match (on, self.since) {
            (true, None) => self.since = Some(Instant::now()),
            (false, Some(s)) => {
                self.total += s.elapsed();
                self.since = None;
            }
            _ => {}
        }
    }
}

/// begin_call, waiting out the user's own activity (the desktop is live).
fn begin(ctl: &Controller, name: &str) -> wm_control::CallToken {
    let t = Instant::now();
    loop {
        match ctl.begin_call(name) {
            Ok(tok) => return tok,
            Err(e) if t.elapsed() < Duration::from_secs(10) => {
                println!("  (begin_call {name}: {} - waiting for the user to be idle)", e.code);
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(e) => panic!("begin_call {name}: {e}"),
        }
    }
}

fn check(ok: bool, what: &str) {
    println!("  [{}] {what}", if ok { "ok" } else { "FAIL" });
}

fn main() {
    wm_core::win::init_process();
    let probe = start_probe();
    let t = Instant::now();
    let ctl = Controller::start(ControlConfig { block_input: true, ..ControlConfig::default() });
    println!("start (hooks installed): {:.2} ms, {:?}", t.elapsed().as_secs_f64() * 1e3, ctl.status());
    let events = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
    let ev2 = events.clone();
    ctl.subscribe(Box::new(move |e| ev2.lock().push(format!("{}:{}", e.event, e.status.state))));
    let mut sup = Sup { since: None, total: Duration::ZERO };
    let _ = ctl.affinity_ok(); // let the overlay self-test finish first

    println!("status(): {:.0} ns/call", median_ns(2000, || {
        std::hint::black_box(ctl.status());
    }));

    // ---- lease 1: injected input passes, checkpoint cost, watchdog renewal
    wait_until(10_000, || ctl.status().state == "ready");
    let t = Instant::now();
    let tok = begin(&ctl, "test");
    let first = t.elapsed().as_secs_f64() * 1e3;
    sup.track(&ctl);
    println!("begin_call first lease (border shown + armed): {first:.2} ms");
    check(ctl.diagnostics().suppressing, "suppressing after begin_call");
    let gate = ctl.gate(&tok);
    let (m0, k0) = (PROBE_MOUSE.load(Relaxed), PROBE_KEY.load(Relaxed));
    let t = Instant::now();
    inject(25);
    let lat = wait_until(500, || PROBE_MOUSE.load(Relaxed) - m0 >= 25 && PROBE_KEY.load(Relaxed) - k0 >= 25);
    check(
        lat.is_some(),
        &format!(
            "25+25 injected mouse/key events passed the armed hooks ({} / {} seen by the probe in {:.2} ms)",
            PROBE_MOUSE.load(Relaxed) - m0,
            PROBE_KEY.load(Relaxed) - k0,
            t.elapsed().as_secs_f64() * 1e3
        ),
    );
    check(ctl.status().state == "ai", "injected input does not trigger takeover");
    println!("checkpoint(): {:.0} ns/call", median_ns(20000, || {
        let _ = std::hint::black_box(gate.checkpoint());
    }));
    // begin_call inside the lease (nested call on the same lease)
    let nested = median_ns(200, || {
        let t2 = ctl.begin_call("nested").unwrap();
        ctl.end_call(t2);
    });
    println!("begin_call+end_call within a lease: {:.2} us/pair", nested / 1e3);
    let t = Instant::now();
    let t2 = ctl.begin_call("nested").unwrap();
    println!("begin_call within a lease (single): {:.1} us", t.elapsed().as_secs_f64() * 1e6);
    ctl.end_call(t2);
    // physical key while armed: swallowed, no state change
    check(ctl.simulate(SimInput::Key { vk: 0x41, down: true }), "physical key down swallowed");
    check(ctl.simulate(SimInput::Key { vk: 0x41, down: false }), "physical key up swallowed");
    std::thread::sleep(Duration::from_millis(1150));
    sup.track(&ctl);
    check(ctl.diagnostics().suppressing && ctl.status().state == "ai", "watchdog renewed the 1 s deadline (still armed after 1.15 s)");
    // takeover chord
    for vk in [0xA2u8, 0xA4, 0xA0] {
        ctl.simulate(SimInput::Key { vk, down: true });
    }
    let t = Instant::now();
    let sw = ctl.simulate(SimInput::Key { vk: 0x08, down: true });
    let lat = wait_until(200, || ctl.status().state == "user");
    sup.track(&ctl);
    check(sw && lat.is_some(), &format!("Ctrl+Alt+Shift+Backspace -> user in {:.2} ms", t.elapsed().as_secs_f64() * 1e3));
    check(!ctl.diagnostics().suppressing, "suppression off after takeover");
    check(gate.checkpoint().is_err_and(|e| e.code == "CONTROL_PREEMPTED"), "checkpoint fails with CONTROL_PREEMPTED");
    println!("  checkpoint error: {}", gate.checkpoint().unwrap_err());
    let held = ctl.begin_call("x").err().map(|e| e.code);
    check(held.as_deref() == Some("PHYSICAL_INPUT_HELD"), &format!("begin_call while chord keys held -> {held:?}"));
    for vk in [0x08u8, 0xA0, 0xA4, 0xA2] {
        check(ctl.simulate(SimInput::Key { vk, down: false }), &format!("chord key 0x{vk:02X} up stays swallowed (quarantine)"));
    }
    ctl.end_call(tok);
    let st = ctl.status();
    let refused = ctl.begin_call("x").err().map(|e| e.json);
    println!("  begin_call during cooldown -> {}", refused.unwrap_or_default());
    check(st.state == "user" && st.wait_seconds > 0.0 && st.wait_seconds <= 0.3, &format!("wait_seconds is the real cooldown ({})", st.wait_seconds));
    let t = Instant::now();
    let r = wait_until(1000, || ctl.status().state == "ready");
    check(r.is_some(), &format!("user -> ready after the 0.3 s cooldown ({:.0} ms)", t.elapsed().as_secs_f64() * 1e3));

    // ---- lease 2: mouse takeover (pending, then 120 px)
    let tok = begin(&ctl, "test2");
    sup.track(&ctl);
    check(ctl.simulate(SimInput::Move { x: 500, y: 500 }), "first physical move swallowed");
    wait_until(100, || ctl.status().state == "takeover_pending" && !ctl.diagnostics().suppressing);
    sup.track(&ctl);
    check(ctl.status().state == "takeover_pending" && !ctl.diagnostics().suppressing, "-> takeover_pending, suppression off");
    ctl.simulate(SimInput::Move { x: 560, y: 520 });
    std::thread::sleep(Duration::from_millis(5));
    check(ctl.status().state == "takeover_pending", "60 px: still pending");
    ctl.simulate(SimInput::Move { x: 640, y: 560 });
    check(wait_until(100, || ctl.status().state == "user").is_some(), "150 px from origin -> user");
    ctl.end_call(tok);
    wait_until(1000, || ctl.status().state == "ready");

    // ---- lease 3: ledger releases an injected hold on takeover
    let tok = begin(&ctl, "test3");
    sup.track(&ctl);
    let gate = ctl.gate(&tok);
    let r0 = PROBE_RELEASE.load(Relaxed);
    check(gate.hold_begin("key:test", HoldKind::Key(VK_UNASSIGNED)).is_ok(), "hold registered");
    gate.record_step();
    gate.record_step();
    ctl.simulate(SimInput::Raw { dx: 80, dy: 0 });
    ctl.simulate(SimInput::Raw { dx: 60, dy: 0 });
    wait_until(200, || ctl.status().state == "user");
    sup.track(&ctl);
    let rel = wait_until(200, || PROBE_RELEASE.load(Relaxed) > r0);
    check(rel.is_some(), "raw 140 units -> user, controller injected the hold's key-up");
    let e = gate.checkpoint().unwrap_err();
    check(e.json.contains("\"executed_steps\":2"), &format!("preemption reports executed_steps: {}", e.json));
    check(gate.hold_end("key:test"), "hold_end after controller release -> re-send up (no physical down delivered)");
    ctl.end_call(tok);
    wait_until(1000, || ctl.status().state == "ready");

    // ---- release + shutdown
    let tok = begin(&ctl, "test4");
    sup.track(&ctl);
    ctl.end_call(tok);
    let t = Instant::now();
    ctl.release();
    sup.track(&ctl);
    check(!ctl.diagnostics().suppressing && ctl.status().state == "ready", &format!("release -> ready in {:.3} ms", t.elapsed().as_secs_f64() * 1e3));
    std::thread::sleep(Duration::from_millis(60));
    println!("events: {:?}", events.lock());
    let d = ctl.diagnostics();
    println!("hooks installed {}, rotations {}", d.hooks_installed, d.hook_rotations);
    let t = Instant::now();
    ctl.shutdown();
    println!("shutdown {:.1} ms; total physical-input suppression {:.2} s", t.elapsed().as_secs_f64() * 1e3, sup.total.as_secs_f64());
    unsafe {
        let _ = PostThreadMessageW(PROBE_TID.load(Acquire), WM_QUIT, WPARAM(0), LPARAM(0));
    }
    let _ = probe.join();
}
