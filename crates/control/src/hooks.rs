//! Input thread: WH_KEYBOARD_LL + WH_MOUSE_LL hooks and a raw-input sink
//! (spec-control §2.5). The hook callbacks only read/write atomics in `Fast`
//! and push into a thread-local ring; the same thread then drains the ring
//! into the state machine. The loop sleeps in MsgWaitForMultipleObjectsEx
//! until the next state deadline (no fixed 10 ms tick). Hooks die with the
//! thread, so a panic or exit always fails open.

use std::cell::{OnceCell, RefCell};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering::*;

use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTS_CONNECTSTATE_CLASS, WTS_CURRENT_SESSION, WTSActive, WTSConnectState, WTSFreeMemory, WTSQuerySessionInformationW,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK,
    RIDEV_REMOVE, RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, PWSTR, w};

use crate::Shared;
use crate::state::{Ev, Fast, MS, SEC, St, WM_MOUSEMOVE, now_ns};

pub(crate) const WM_WAKE: u32 = WM_APP + 1;
const QUEUE_CAP: usize = 4096;
const ROTATE_NS: u64 = 5 * SEC;

const VK_BACK: u8 = 0x08;
const VK_ESCAPE: u8 = 0x1B;

struct Ctx {
    sh: Arc<Shared>,
    q: RefCell<VecDeque<Ev>>,
}

thread_local! {
    static CTX: OnceCell<Ctx> = const { OnceCell::new() };
}

#[inline]
fn with_ctx<R>(f: impl FnOnce(&Ctx) -> R) -> Option<R> {
    CTX.with(|c| c.get().map(f))
}

fn push(c: &Ctx, ev: Ev) {
    let mut q = c.q.borrow_mut();
    if q.len() >= QUEUE_CAP {
        // Coordinator is not keeping up: never risk swallowing input blindly.
        c.sh.fast.fail_open();
        c.sh.rotate.store(true, Release);
        return;
    }
    q.push_back(ev);
}

// ------------------------------------------------------------------ hook decisions (pure)

fn norm_mod(vk: u8) -> u8 {
    match vk {
        0xA0 | 0xA1 => 0x10,
        0xA2 | 0xA3 => 0x11,
        0xA4 | 0xA5 => 0x12,
        v => v,
    }
}

/// Keyboard hook decision for a physical key. Returns (swallow, event).
pub(crate) fn key_decide(f: &Fast, now: u64, vk: u8, down: bool) -> (bool, Option<Ev>) {
    f.last_physical.store(now, Release);
    let was_down = f.pressed.test(vk);
    f.pressed.set(vk, down);
    if f.quarantine.test(vk) {
        if !down {
            f.quarantine.set(vk, false);
            return (true, Some(Ev::Key { down: false, delivered: false }));
        }
        return (true, None);
    }
    let swallowing = f.swallowing(now);
    // Esc alone is the force-stop key: it takes over at once, like the chord.
    if down && vk == VK_ESCAPE && !was_down && swallowing && !f.fast_takeover.load(Acquire) {
        f.quarantine.set(vk, true);
        f.fast_takeover.store(true, Release);
        f.suppress.store(false, Release);
        f.ledger_blocked.store(true, Release);
        return (true, Some(Ev::Hotkey));
    }
    if down && vk == VK_BACK && !was_down && swallowing && !f.fast_takeover.load(Acquire) {
        let mut held = [false; 3];
        for i in 0..=255u8 {
            if f.pressed.test(i) {
                match norm_mod(i) {
                    0x10 => held[0] = true,
                    0x11 => held[1] = true,
                    0x12 => held[2] = true,
                    _ => {}
                }
            }
        }
        if held.iter().all(|h| *h) {
            f.quarantine.copy_from(&f.pressed);
            f.fast_takeover.store(true, Release);
            f.suppress.store(false, Release);
            f.ledger_blocked.store(true, Release);
            return (true, Some(Ev::Hotkey));
        }
    }
    // Never swallow the up of a down that reached the app (no stuck keys).
    let swallow = swallowing && (down || !f.delivered.test(vk));
    if !swallow {
        f.delivered.set(vk, down);
    } else if !down {
        f.delivered.set(vk, false);
    }
    (swallow, Some(Ev::Key { down, delivered: !swallow }))
}

fn button_of(msg: u32, mouse_data: u32) -> Option<(u8, bool)> {
    Some(match msg {
        0x201 => (0, true),
        0x202 => (0, false),
        0x204 => (1, true),
        0x205 => (1, false),
        0x207 => (2, true),
        0x208 => (2, false),
        0x20B | 0x20C => (if (mouse_data >> 16) & 0xFFFF == 2 { 4 } else { 3 }, msg == 0x20B),
        _ => return None,
    })
}

/// Mouse hook decision for a physical mouse message. Returns (swallow, event).
pub(crate) fn mouse_decide(f: &Fast, now: u64, msg: u32, x: i32, y: i32, mouse_data: u32) -> (bool, Ev) {
    f.last_physical.store(now, Release);
    let swallowing = f.swallowing(now);
    if msg == WM_MOUSEMOVE && swallowing {
        // Pause the AI before the coordinator even sees the event.
        f.fast_pending.store(true, Release);
        f.ledger_blocked.store(true, Release);
    }
    let btn = button_of(msg, mouse_data);
    let mut swallow = swallowing;
    if let Some((b, down)) = btn {
        let bit = 1u8 << b;
        if down {
            f.mouse_down.fetch_or(bit, AcqRel);
        } else {
            f.mouse_down.fetch_and(!bit, AcqRel);
            if f.delivered_mouse.load(Acquire) & bit != 0 {
                swallow = false;
            }
        }
        if !swallow && down {
            f.delivered_mouse.fetch_or(bit, AcqRel);
        } else if !down {
            f.delivered_mouse.fetch_and(!bit, AcqRel);
        }
    }
    let active = matches!(btn, Some((_, true))) || msg == 0x20A || msg == 0x20E;
    (swallow, Ev::Point { x, y, msg, active, delivered: !swallow })
}

// ------------------------------------------------------------------ callbacks

unsafe extern "system" fn kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
        if k.flags.0 & (LLKHF_INJECTED.0 | LLKHF_LOWER_IL_INJECTED.0) == 0 && k.vkCode < 256 {
            let down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let swallow = with_ctx(|c| {
                let (s, ev) = key_decide(&c.sh.fast, now_ns(), k.vkCode as u8, down);
                if let Some(ev) = ev {
                    push(c, ev);
                }
                s
            });
            if swallow == Some(true) {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let m = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        if m.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) == 0 {
            let swallow = with_ctx(|c| {
                let (s, ev) = mouse_decide(&c.sh.fast, now_ns(), wp.0 as u32, m.pt.x, m.pt.y, m.mouseData);
                push(c, ev);
                s
            });
            if swallow == Some(true) {
                return LRESULT(1);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn sink_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_INPUT {
        let mut raw = RAWINPUT::default();
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let n = unsafe {
            GetRawInputData(
                HRAWINPUT(lp.0 as *mut _),
                RID_INPUT,
                Some(&mut raw as *mut _ as *mut _),
                &mut size,
                std::mem::size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if n != u32::MAX && raw.header.dwType == RIM_TYPEMOUSE.0 && !raw.header.hDevice.0.is_null() {
            let m = unsafe { raw.data.mouse };
            if m.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0 && (m.lLastX != 0 || m.lLastY != 0) {
                with_ctx(|c| {
                    let now = now_ns();
                    let f = &c.sh.fast;
                    f.last_physical.store(now, Release);
                    if f.swallowing(now) {
                        f.fast_pending.store(true, Release);
                        f.ledger_blocked.store(true, Release);
                    }
                    push(c, Ev::Raw { dev: raw.header.hDevice.0 as isize, dx: m.lLastX, dy: m.lLastY });
                });
            }
        }
    }
    unsafe { DefWindowProcW(h, msg, wp, lp) }
}

// ------------------------------------------------------------------ desktop check

/// The session is active and the input desktop is "Default" (not the lock
/// screen / UAC secure desktop).
pub(crate) fn interactive_desktop() -> bool {
    unsafe {
        let mut buf = PWSTR::null();
        let mut len = 0u32;
        if WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSConnectState, &mut buf, &mut len).is_ok() {
            let st = *(buf.0 as *const WTS_CONNECTSTATE_CLASS);
            WTSFreeMemory(buf.0 as *mut _);
            if st != WTSActive {
                return false;
            }
        }
        let Ok(d) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) else {
            return false;
        };
        let mut name = [0u16; 64];
        let mut need = 0u32;
        let ok = GetUserObjectInformationW(
            HANDLE(d.0),
            UOI_NAME,
            Some(name.as_mut_ptr() as *mut _),
            (name.len() * 2) as u32,
            Some(&mut need),
        )
        .is_ok();
        let _ = CloseDesktop(d);
        ok && wm_core::text::from_wide(&name).eq_ignore_ascii_case("default")
    }
}

/// GetAsyncKeyState for a mouse button bit (0=L 1=R 2=M 3=X1 4=X2). L/R
/// are checked both ways because GetAsyncKeyState reports physical buttons.
pub(crate) fn button_down(bit: u8) -> bool {
    let down = |vk: i32| unsafe { GetAsyncKeyState(vk) } < 0;
    match bit {
        0 | 1 => down(0x01) || down(0x02),
        2 => down(0x04),
        3 => down(0x05),
        4 => down(0x06),
        _ => false,
    }
}

// ------------------------------------------------------------------ thread

struct Hooks {
    kb: Option<HHOOK>,
    mouse: Option<HHOOK>,
}

fn install(hmod: HINSTANCE) -> Option<Hooks> {
    unsafe {
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hmod), 0).ok()?;
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), Some(hmod), 0) {
            Ok(kb) => Some(Hooks { kb: Some(kb), mouse: Some(mouse) }),
            Err(_) => {
                let _ = UnhookWindowsHookEx(mouse);
                None
            }
        }
    }
}

impl Hooks {
    fn remove(&mut self) {
        unsafe {
            if let Some(h) = self.kb.take() {
                let _ = UnhookWindowsHookEx(h);
            }
            if let Some(h) = self.mouse.take() {
                let _ = UnhookWindowsHookEx(h);
            }
        }
    }
}

pub(crate) fn run(sh: Arc<Shared>, ready: crossbeam_channel::Sender<()>) {
    let tid = unsafe { GetCurrentThreadId() };
    sh.input_tid.store(tid, Release);
    CTX.with(|c| {
        let _ = c.set(Ctx { sh: sh.clone(), q: RefCell::new(VecDeque::with_capacity(QUEUE_CAP)) });
    });
    let hmod: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }.map(|m| HINSTANCE(m.0)).unwrap_or_default();
    let cls = w!("WmControlInputSink");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(sink_proc),
        hInstance: hmod,
        lpszClassName: cls,
        ..Default::default()
    };
    unsafe { RegisterClassExW(&wc) };
    let sink = unsafe {
        CreateWindowExW(WINDOW_EX_STYLE(0), cls, cls, WINDOW_STYLE(0), 0, 0, 0, 0, None, None, Some(hmod), None)
    }
    .ok();
    if let Some(s) = sink {
        let dev = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: RIDEV_INPUTSINK, hwndTarget: s };
        let _ = unsafe { RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) };
    }
    let mut hooks = install(hmod);
    sh.hooks_ok.store(hooks.is_some(), Release);
    let mut rotated = now_ns();
    sh.rotations.store(0, Relaxed);
    if hooks.is_some() && interactive_desktop() {
        let now = now_ns();
        let mut fx = Vec::new();
        {
            let mut c = sh.core.lock();
            sh.fast.emergency.store(false, Release);
            c.set_state(&sh.fast, St::Ready, now, &mut fx);
        }
        sh.run_effects(fx);
    }
    sh.input_alive.store(true, Release);
    let _ = ready.send(());

    let mut msg = MSG::default();
    let mut batch: Vec<Ev> = Vec::with_capacity(64);
    'main: loop {
        let now = now_ns();
        sh.input_beat.store(now, Release);
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                break 'main;
            }
            if msg.message != WM_WAKE {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        if sh.stop.load(Acquire) {
            break;
        }
        CTX.with(|c| {
            if let Some(c) = c.get() {
                batch.extend(c.q.borrow_mut().drain(..));
            }
        });
        while let Ok(ev) = sh.test_rx.try_recv() {
            batch.push(ev);
        }
        let now = now_ns();
        let mut fx = Vec::new();
        let (next, live) = {
            let mut c = sh.core.lock();
            for ev in batch.drain(..) {
                c.handle(&sh.fast, ev, now, &mut fx);
            }
            c.tick(&sh.fast, now, &mut fx);
            (c.next_wake(&sh.fast), matches!(c.state, St::Ai | St::Pending))
        };
        sh.run_effects(fx);

        // Hook rotation guards against Windows silently dropping LL hooks
        // (LowLevelHooksTimeout). New hooks go in before old ones come out,
        // and the swap happens while this thread is not dispatching, so no
        // event is missed and no checkpoint has to fail for it.
        if sh.rotate.swap(false, AcqRel) || now.saturating_sub(rotated) >= ROTATE_NS || hooks.is_none() {
            if let Some(mut new) = install(hmod) {
                if let Some(mut old) = hooks.replace(Hooks { kb: new.kb.take(), mouse: new.mouse.take() }) {
                    old.remove();
                }
                sh.hooks_ok.store(true, Release);
                sh.rotations.fetch_add(1, Relaxed);
            } else if hooks.is_none() {
                sh.hooks_ok.store(false, Release);
            }
            rotated = now;
        }

        // Sleep until the next deadline; 250 ms cap while the lease is live
        // so the watchdog sees a fresh heartbeat.
        let cap = if live { 250 * MS } else { ROTATE_NS };
        let due = (rotated + ROTATE_NS).min(next.unwrap_or(u64::MAX)).min(now + cap);
        let ms = (due.saturating_sub(now_ns()) + MS - 1) / MS;
        unsafe {
            MsgWaitForMultipleObjectsEx(None, ms.min(5000) as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }
    sh.input_alive.store(false, Release);
    if let Some(mut h) = hooks {
        h.remove();
    }
    sh.hooks_ok.store(false, Release);
    if sink.is_some() {
        let dev = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: RIDEV_REMOVE, hwndTarget: HWND::default() };
        let _ = unsafe { RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) };
    }
    if let Some(s) = sink {
        let _ = unsafe { DestroyWindow(s) };
    }
    let _ = unsafe { UnregisterClassW(cls, Some(hmod)) };
}

/// Wake the input thread so it re-evaluates its timer (lease end, release).
pub(crate) fn wake(tid: u32) {
    if tid != 0 {
        let _ = unsafe { PostThreadMessageW(tid, WM_WAKE, WPARAM(0), LPARAM(0)) };
    }
}

/// Post WM_QUIT to the input thread.
pub(crate) fn quit(tid: u32) {
    if tid != 0 {
        let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DEADLINE_NS;

    fn armed() -> (Fast, u64) {
        let f = Fast::new(|_| false);
        let t = now_ns();
        f.suppress.store(true, Relaxed);
        f.deadline.store(t + DEADLINE_NS, Relaxed);
        (f, t)
    }

    #[test]
    fn keys_swallowed_while_armed() {
        let (f, t) = armed();
        let (s, ev) = key_decide(&f, t, 0x41, true);
        assert!(s);
        assert_eq!(ev, Some(Ev::Key { down: true, delivered: false }));
        assert!(f.pressed.test(0x41) && !f.delivered.test(0x41));
        let (s, _) = key_decide(&f, t + DEADLINE_NS + 1, 0x42, true);
        assert!(!s, "past the deadline everything passes (fail open)");
        assert!(f.delivered.test(0x42));
        let (s, _) = key_decide(&f, t, 0x42, false);
        assert!(!s, "the up of a delivered down is never swallowed");
    }

    #[test]
    fn chord_quarantines() {
        let (f, t) = armed();
        for vk in [0xA2u8, 0xA4, 0xA0] {
            assert!(key_decide(&f, t, vk, true).0);
        }
        let (s, ev) = key_decide(&f, t, VK_BACK, true);
        assert!(s);
        assert_eq!(ev, Some(Ev::Hotkey));
        assert!(f.fast_takeover.load(Relaxed) && !f.suppress.load(Relaxed));
        // suppression is off, but chord keys stay swallowed until released
        assert!(key_decide(&f, t, 0xA2, false).0);
        assert!(!f.quarantine.test(0xA2));
        assert!(!key_decide(&f, t, 0x41, true).0);
    }

    #[test]
    fn escape_force_stops() {
        let (f, t) = armed();
        let (s, ev) = key_decide(&f, t, VK_ESCAPE, true);
        assert!(s);
        assert_eq!(ev, Some(Ev::Hotkey));
        assert!(f.fast_takeover.load(Relaxed) && !f.suppress.load(Relaxed));
        // the Esc up stays swallowed, then input flows to the user
        assert!(key_decide(&f, t, VK_ESCAPE, false).0);
        assert!(!f.quarantine.test(VK_ESCAPE));
        assert!(!key_decide(&f, t, 0x41, true).0);
        // not armed: Esc is an ordinary key
        let g = Fast::new(|_| false);
        assert_eq!(key_decide(&g, t, VK_ESCAPE, true), (false, Some(Ev::Key { down: true, delivered: true })));
    }

    #[test]
    fn mouse_rules() {
        let (f, t) = armed();
        let (s, ev) = mouse_decide(&f, t, WM_MOUSEMOVE, 10, 10, 0);
        assert!(s && f.fast_pending.load(Relaxed) && f.ledger_blocked.load(Relaxed));
        assert!(matches!(ev, Ev::Point { active: false, delivered: false, .. }));
        let (s, ev) = mouse_decide(&f, t, 0x201, 10, 10, 0);
        assert!(s && f.mouse_down.load(Relaxed) == 1);
        assert!(matches!(ev, Ev::Point { active: true, delivered: false, .. }));
        f.suppress.store(false, Relaxed);
        let (s, _) = mouse_decide(&f, t, 0x204, 10, 10, 0);
        assert!(!s && f.delivered_mouse.load(Relaxed) == 2);
        f.suppress.store(true, Relaxed);
        let (s, _) = mouse_decide(&f, t, 0x205, 10, 10, 0);
        assert!(!s, "up of a delivered right-down passes");
        assert_eq!(button_of(0x20B, 2 << 16), Some((4, true)));
    }
}
