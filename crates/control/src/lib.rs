//! Control lease + overlay. CONTRACT FILE: keep the public signatures.
//!
//! Behaviour spec: docs/spec-control.md §2 (state machine, hooks, watchdog,
//! ledger, error JSON, notifications) with the fixes listed in §7, and the
//! visual spec in docs/DESIGN.md §3 (border effects, capture pulse, AI arrow).
//!
//! Threads: input (LL hooks + raw input + state timers), watchdog (250 ms,
//! fail-open deadline), overlay (all HWNDs, DwmFlush-paced while visible,
//! GetMessage while hidden), notifier (20 ms batches). The caller's thread
//! runs begin_call/checkpoint directly (one mutex, no thread hop).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use parking_lot::{Condvar, Mutex};
use serde::Serialize;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    MAPVK_VK_TO_VSC, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEINPUT, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY,
};
use wm_core::{Gate, GateError, HoldKind, PointerEvent};

mod hooks;
mod overlay;
pub mod render;
mod state;
pub mod syscursor;

pub use overlay::OverlayStats;
use overlay::{Cmd, OverlayHandle};
use state::{Cfg, Core, Effect, Ev, Fast, Hold, SEC, St, gate_error, now_ns};

#[derive(Clone, Debug)]
pub struct ControlConfig {
    /// Swallow physical input while the AI is armed (env WINMCP_BLOCK_INPUT, default true).
    pub block_input: bool,
    /// Show overlay (env WINMCP_OVERLAY, default true).
    pub overlay: bool,
    /// Lease hold after the last call, seconds (env WINMCP_LEASE_SECS, default 15).
    pub lease_secs: f64,
    /// User idle cooldown and pending settle, seconds (env WINMCP_COOLDOWN_SECS, default 0.3).
    pub cooldown_secs: f64,
    /// Takeover thresholds (env WINMCP_TAKEOVER_PX / WINMCP_TAKEOVER_UNITS, default 120, 40..=2000).
    pub takeover_px: u32,
    pub takeover_units: u32,
    /// Hide the system pointer while the AI arrow is shown (env WINMCP_HIDE_CURSOR, default true).
    pub hide_cursor: bool,
}

impl ControlConfig {
    pub fn from_env() -> Self {
        use wm_core::util::{env_bool, env_f64, env_u64};
        let thr = |name: &str| env_u64(name, 120).clamp(40, 2000) as u32;
        ControlConfig {
            block_input: env_bool("WINMCP_BLOCK_INPUT", true),
            overlay: env_bool("WINMCP_OVERLAY", true),
            lease_secs: env_f64("WINMCP_LEASE_SECS", 15.0).clamp(0.0, 3600.0),
            cooldown_secs: env_f64("WINMCP_COOLDOWN_SECS", 0.3).clamp(0.0, 60.0),
            takeover_px: thr("WINMCP_TAKEOVER_PX"),
            takeover_units: thr("WINMCP_TAKEOVER_UNITS"),
            hide_cursor: env_bool("WINMCP_HIDE_CURSOR", true),
        }
    }
}

impl Default for ControlConfig {
    fn default() -> Self {
        ControlConfig {
            block_input: true,
            overlay: true,
            lease_secs: 15.0,
            cooldown_secs: 0.3,
            takeover_px: 120,
            takeover_units: 120,
            hide_cursor: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Status {
    /// "unavailable" | "ready" | "user" | "ai" | "takeover_pending"
    pub state: String,
    pub generation: u64,
    /// Seconds until the AI may act again (real cooldown), 0 unless state=="user".
    pub wait_seconds: f64,
}

/// Events pushed to the MCP client as notifications/message
/// (level "notice", logger "windows-mcp.control").
#[derive(Clone, Debug, Serialize)]
pub struct ControlEvent {
    /// "USER_CONTROL" | "AI_CONTROL_AVAILABLE"
    pub event: String,
    pub status: Status,
}

pub struct CallToken {
    pub generation: u64,
}

/// Runtime diagnostics (not part of the model-facing contract).
#[derive(Clone, Debug, Default)]
pub struct Diagnostics {
    /// Physical input is being swallowed right now.
    pub suppressing: bool,
    pub hooks_installed: bool,
    pub hook_rotations: u64,
    pub overlay: Option<OverlayStats>,
    /// Every overlay HWND (border strips, arrow, ripple).
    pub overlay_hwnds: Vec<isize>,
}

/// Synthetic physical input for tests: runs the real hook decision code
/// and feeds the state machine exactly like a hook event would.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub enum SimInput {
    Move { x: i32, y: i32 },
    Key { vk: u8, down: bool },
    Raw { dx: i32, dy: i32 },
}

type Listener = Box<dyn Fn(ControlEvent) + Send + Sync>;

pub(crate) struct Shared {
    pub fast: Fast,
    pub core: Mutex<Core>,
    pub input_tid: AtomicU32,
    pub input_alive: AtomicBool,
    pub input_beat: AtomicU64,
    pub hooks_ok: AtomicBool,
    pub rotate: AtomicBool,
    pub rotations: AtomicU64,
    pub stop: AtomicBool,
    overlay: Option<Arc<OverlayHandle>>,
    notify_tx: Mutex<Option<Sender<ControlEvent>>>,
    subs: Arc<Mutex<Vec<Listener>>>,
    test_tx: Sender<Ev>,
    pub test_rx: Receiver<Ev>,
    cur_gate: Mutex<Option<Arc<CallGate>>>,
    wd: (Mutex<bool>, Condvar),
    threads: Mutex<Vec<JoinHandle<()>>>,
}

pub struct Controller {
    _private: (),
    sh: Arc<Shared>,
}

// ------------------------------------------------------------------ injected ups

fn is_extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2D | 0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5)
}

/// Inject the ups for these holds (tagged as our input). Returns the ones that failed.
fn send_ups(kinds: &[HoldKind]) -> Vec<HoldKind> {
    if kinds.is_empty() {
        return Vec::new();
    }
    let ev: Vec<INPUT> = kinds
        .iter()
        .map(|k| match *k {
            HoldKind::Key(vk) => {
                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
                let mut fl = KEYEVENTF_KEYUP;
                if is_extended(vk) {
                    fl |= KEYEVENTF_EXTENDEDKEY;
                }
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(vk),
                            wScan: scan,
                            dwFlags: KEYBD_EVENT_FLAGS(fl.0),
                            time: 0,
                            dwExtraInfo: wm_input::INJECT_TAG,
                        },
                    },
                }
            }
            HoldKind::Mouse(b) => INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: match b {
                            1 => MOUSEEVENTF_RIGHTUP,
                            2 => MOUSEEVENTF_MIDDLEUP,
                            _ => MOUSEEVENTF_LEFTUP,
                        },
                        time: 0,
                        dwExtraInfo: wm_input::INJECT_TAG,
                    },
                },
            },
        })
        .collect();
    let n = unsafe { SendInput(&ev, std::mem::size_of::<INPUT>() as i32) } as usize;
    kinds[n.min(kinds.len())..].to_vec()
}

// ------------------------------------------------------------------ shared logic

impl Shared {
    pub(crate) fn run_effects(&self, fx: Vec<Effect>) {
        for e in fx {
            match e {
                Effect::Overlay(st, g) => {
                    if let Some(o) = &self.overlay {
                        o.send(Cmd::State(st, g));
                    }
                }
                Effect::Notify(ev) => {
                    if let Some(tx) = &*self.notify_tx.lock() {
                        let _ = tx.send(ev);
                    }
                }
                Effect::Release(kinds) => {
                    let failed = send_ups(&kinds);
                    if !failed.is_empty() {
                        // Could not release (secure desktop?): fail open and keep the
                        // holds so recovery retries before the AI may act again.
                        self.fast.fail_open();
                        let mut fx2 = Vec::new();
                        {
                            let mut c = self.core.lock();
                            c.set_state(&self.fast, St::Unavailable, now_ns(), &mut fx2);
                            for h in c.holds.iter_mut().filter(|h| failed.contains(&h.kind)) {
                                h.released = false;
                            }
                        }
                        self.run_effects(fx2);
                    }
                }
            }
        }
    }

    fn wake_input(&self) {
        hooks::wake(self.input_tid.load(Acquire));
    }

    fn status(&self) -> Status {
        let now = now_ns();
        let mut fx = Vec::new();
        let st = {
            let mut c = self.core.lock();
            c.tick(&self.fast, now, &mut fx);
            c.status(&self.fast, now)
        };
        if !fx.is_empty() {
            self.run_effects(fx);
        }
        st
    }

    fn arm(&self, generation: u64) -> bool {
        let ok = self.core.lock().arm(&self.fast, generation, now_ns());
        if ok {
            self.wake_input();
        }
        ok
    }

    fn begin_call(self: &Arc<Self>) -> Result<CallToken, GateError> {
        let now = now_ns();
        let mut fx = Vec::new();
        let r = {
            let mut c = self.core.lock();
            c.tick(&self.fast, now, &mut fx);
            if self.fast.held() {
                self.fast.heal(now);
            }
            if let Some(code) = c.refuse(&self.fast) {
                Err(gate_error(code, &c.status(&self.fast, now), None))
            } else {
                c.holds.retain(|h| !h.released);
                if !c.holds.is_empty() {
                    self.fast.fail_open();
                    c.set_state(&self.fast, St::Unavailable, now, &mut fx);
                    Err(gate_error("CONTROL_UNAVAILABLE", &c.status(&self.fast, now), None))
                } else {
                    c.set_state(&self.fast, St::Ai, now, &mut fx);
                    c.active_calls += 1;
                    Ok((c.generation, c.armed))
                }
            }
        };
        self.run_effects(fx);
        let (generation, armed) = r?;
        if !armed {
            let shown = self.overlay.as_ref().is_none_or(|o| o.wait_shown(generation, Duration::from_millis(250)));
            let mut fx = Vec::new();
            let res = {
                let mut c = self.core.lock();
                let now = now_ns();
                if !shown {
                    // The user cannot see that the AI acts: never arm suppression.
                    self.fast.fail_open();
                    c.set_state(&self.fast, St::Unavailable, now, &mut fx);
                }
                if c.arm(&self.fast, generation, now) {
                    Ok(())
                } else {
                    c.active_calls = c.active_calls.saturating_sub(1);
                    if c.active_calls == 0 {
                        c.lease_until = now;
                    }
                    let st = c.status(&self.fast, now);
                    let code = match st.state.as_str() {
                        "user" => "USER_CONTROL",
                        "takeover_pending" => "TAKEOVER_PENDING",
                        "unavailable" => "CONTROL_UNAVAILABLE",
                        _ => "CONTROL_PREEMPTED",
                    };
                    Err(gate_error(code, &st, None))
                }
            };
            self.run_effects(fx);
            self.wake_input();
            res?;
        }
        *self.cur_gate.lock() =
            Some(Arc::new(CallGate { sh: Arc::downgrade(self), generation, steps: AtomicU32::new(0) }));
        Ok(CallToken { generation })
    }

    fn end_call(&self, generation: u64) {
        {
            let mut c = self.core.lock();
            c.active_calls = c.active_calls.saturating_sub(1);
            if c.active_calls == 0 && matches!(c.state, St::Ai | St::Pending) {
                let now = now_ns();
                c.lease_until = if std::mem::take(&mut c.end_now) { now } else { now + c.cfg.lease_ns };
            }
        }
        let mut g = self.cur_gate.lock();
        if g.as_ref().is_some_and(|x| x.generation == generation) {
            *g = None;
        }
        drop(g);
        self.wake_input();
    }

    fn checkpoint(&self, generation: u64, steps: u32) -> Result<(), GateError> {
        let c = self.core.lock();
        c.check(&self.fast, generation)
            .map_err(|code| gate_error(code, &c.status(&self.fast, now_ns()), Some(steps)))
    }

    fn hold_begin(&self, generation: u64, id: &'static str, kind: HoldKind, steps: u32) -> Result<(), GateError> {
        let mut c = self.core.lock();
        let now = now_ns();
        if self.fast.ledger_blocked.load(Acquire) {
            return Err(gate_error(c.preempt_code(), &c.status(&self.fast, now), Some(steps)));
        }
        if let Err(code) = c.check(&self.fast, generation) {
            return Err(gate_error(code, &c.status(&self.fast, now), Some(steps)));
        }
        c.holds.retain(|h| h.id != id);
        c.holds.push(Hold { id, kind, released: false });
        Ok(())
    }

    fn hold_end(&self, id: &'static str) -> bool {
        let mut c = self.core.lock();
        match c.holds.iter().position(|h| h.id == id) {
            // Even if the controller already released it, re-send the up: it
            // covers a down that raced the release; a duplicate up is harmless.
            Some(i) => !self.fast.physical_delivered(c.holds.remove(i).kind),
            None => true,
        }
    }

    fn release(&self) {
        let now = now_ns();
        let mut fx = Vec::new();
        {
            let mut c = self.core.lock();
            c.lease_until = 0;
            if c.active_calls > 0 {
                c.end_now = true;
            } else if matches!(c.state, St::Ai | St::Pending) {
                c.set_state(&self.fast, St::Ready, now, &mut fx);
            }
        }
        self.run_effects(fx);
        self.wake_input();
    }
}

// ------------------------------------------------------------------ gate

struct CallGate {
    sh: Weak<Shared>,
    generation: u64,
    steps: AtomicU32,
}

fn gone() -> GateError {
    GateError {
        code: "CONTROL_UNAVAILABLE".into(),
        json: r#"{"code":"CONTROL_UNAVAILABLE","status":{"state":"unavailable","generation":0,"wait_seconds":0.0}}"#.into(),
    }
}

impl Gate for CallGate {
    fn checkpoint(&self) -> Result<(), GateError> {
        match self.sh.upgrade() {
            Some(sh) => sh.checkpoint(self.generation, self.steps.load(Relaxed)),
            None => Err(gone()),
        }
    }
    fn record_step(&self) {
        self.steps.fetch_add(1, Relaxed);
    }
    fn hold_begin(&self, id: &'static str, kind: HoldKind) -> Result<(), GateError> {
        match self.sh.upgrade() {
            Some(sh) => sh.hold_begin(self.generation, id, kind, self.steps.load(Relaxed)),
            None => Err(gone()),
        }
    }
    fn hold_end(&self, id: &'static str) -> bool {
        self.sh.upgrade().is_none_or(|sh| sh.hold_end(id))
    }
    fn pointer(&self, ev: PointerEvent) {
        if let Some(sh) = self.sh.upgrade() {
            if let Some(o) = &sh.overlay {
                o.send_pointer(ev, wm_core::win::cursor_pos());
            }
        }
    }
    fn approach(&self, p: wm_core::Point) -> Result<(), GateError> {
        let Some(sh) = self.sh.upgrade() else { return Err(gone()) };
        let Some(o) = &sh.overlay else { return Ok(()) };
        let seq = o.send_pointer(PointerEvent::Move(p), wm_core::win::cursor_pos());
        if render::cursor_speed() == render::CursorSpeed::Instant {
            return Ok(());
        }
        // Wait for the arrow in short slices, so a takeover stops the call at once. The cap is
        // well past the longest glide: a stalled overlay must never hang the tool.
        let end = std::time::Instant::now() + Duration::from_millis(1500);
        while !o.wait_arrived(seq, Duration::from_millis(15)) && std::time::Instant::now() < end {
            self.checkpoint()?;
        }
        // The brief, slightly uneven pause of a hand settling before it presses.
        std::thread::sleep(Duration::from_millis(60 + now_ns() / 1_000 % 50));
        self.checkpoint()
    }
    fn animated(&self) -> bool {
        render::cursor_speed() == render::CursorSpeed::Normal
            && self.sh.upgrade().is_some_and(|sh| sh.overlay.is_some())
    }
}

// ------------------------------------------------------------------ threads

fn watchdog(sh: Arc<Shared>) {
    loop {
        {
            let mut g = sh.wd.0.lock();
            if !*g {
                let _ = sh.wd.1.wait_for(&mut g, Duration::from_millis(250));
            }
            if *g {
                break;
            }
        }
        let now = now_ns();
        let input_ok = sh.input_alive.load(Acquire) && sh.hooks_ok.load(Acquire);
        let overlay_ok = sh.overlay.as_ref().is_none_or(|o| o.healthy(now));
        let desk = hooks::interactive_desktop();
        // Lock contention is a retry, not an emergency: the deadline set by the
        // last renewal still bounds suppression to 1 s.
        let Some(mut c) = sh.core.try_lock() else { continue };
        let live = matches!(c.state, St::Ai | St::Pending);
        let beat_ok = !live || now.saturating_sub(sh.input_beat.load(Acquire)) < SEC;
        let healthy = input_ok && beat_ok && overlay_ok && desk;
        let mut fx = Vec::new();
        if !healthy {
            sh.fast.fail_open();
            // Failing open hands the desktop back: the user needs to see their pointer.
            syscursor::restore();
            if !input_ok || !beat_ok {
                sh.rotate.store(true, Release);
            }
            c.set_state(&sh.fast, St::Unavailable, now, &mut fx);
        } else if sh.fast.emergency.load(Acquire) || c.state == St::Unavailable {
            // Recover: release any holds first, then hand control to the user
            // (ready again after the cooldown).
            let kinds: Vec<HoldKind> = c
                .holds
                .iter_mut()
                .filter(|h| !h.released)
                .map(|h| {
                    h.released = true;
                    h.kind
                })
                .filter(|k| !sh.fast.physical_delivered(*k))
                .collect();
            drop(c);
            let failed = send_ups(&kinds);
            let mut c = sh.core.lock();
            if failed.is_empty() {
                sh.fast.emergency.store(false, Release);
                sh.fast.fast_takeover.store(false, Release);
                sh.fast.fast_pending.store(false, Release);
                c.last_user = now;
                c.set_state(&sh.fast, St::User, now, &mut fx);
            } else {
                for h in c.holds.iter_mut().filter(|h| failed.contains(&h.kind)) {
                    h.released = false;
                }
            }
            drop(c);
            sh.run_effects(fx);
            sh.wake_input();
            continue;
        } else {
            c.update_suppress(&sh.fast, now);
        }
        drop(c);
        sh.run_effects(fx);
    }
}

fn notifier(rx: Receiver<ControlEvent>, subs: Arc<Mutex<Vec<Listener>>>) {
    let mut last = 0u64;
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        let end = std::time::Instant::now() + Duration::from_millis(20);
        while let Ok(e) = rx.recv_deadline(end) {
            batch.push(e);
        }
        batch.sort_by_key(|e| e.status.generation);
        for e in batch {
            if e.status.generation <= last {
                continue;
            }
            last = e.status.generation;
            for s in subs.lock().iter() {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s(e.clone())));
            }
        }
    }
}

impl Controller {
    /// Start hooks, watchdog and overlay threads. Never fails hard: if the
    /// desktop is not interactive (locked/UAC) start in "unavailable" and
    /// recover in the watchdog. Overlay windows are pre-created hidden so the
    /// first lease shows the border in < 5 ms.
    pub fn start(cfg: ControlConfig) -> Arc<Controller> {
        wm_core::win::init_process();
        let core_cfg = Cfg {
            block_input: cfg.block_input,
            overlay: cfg.overlay,
            lease_ns: (cfg.lease_secs.max(0.0) * 1e9) as u64,
            cooldown_ns: (cfg.cooldown_secs.max(0.0) * 1e9) as u64,
            px: cfg.takeover_px.clamp(40, 2000) as f64,
            units: cfg.takeover_units.clamp(40, 2000) as f64,
        };
        syscursor::set_enabled(cfg.overlay && cfg.hide_cursor);
        let overlay = cfg.overlay.then(OverlayHandle::start);
        let (ntx, nrx) = unbounded();
        let (ttx, trx) = unbounded();
        let sh = Arc::new(Shared {
            fast: Fast::new(hooks::button_down),
            core: Mutex::new(Core::new(core_cfg)),
            input_tid: AtomicU32::new(0),
            input_alive: AtomicBool::new(false),
            input_beat: AtomicU64::new(now_ns()),
            hooks_ok: AtomicBool::new(false),
            rotate: AtomicBool::new(false),
            rotations: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            overlay,
            notify_tx: Mutex::new(Some(ntx)),
            subs: Arc::new(Mutex::new(Vec::new())),
            test_tx: ttx,
            test_rx: trx,
            cur_gate: Mutex::new(None),
            wd: (Mutex::new(false), Condvar::new()),
            threads: Mutex::new(Vec::new()),
        });
        if let Some(o) = &sh.overlay {
            let w = Arc::downgrade(&sh);
            let _ = o.arm.set(Box::new(move |g| {
                if let Some(s) = w.upgrade() {
                    s.arm(g);
                }
            }));
        }
        let mut threads = Vec::new();
        let subs = sh.subs.clone();
        if let Ok(t) = std::thread::Builder::new().name("wm-control-notify".into()).spawn(move || notifier(nrx, subs)) {
            threads.push(t);
        }
        let (rtx, rrx) = bounded(1);
        let s = sh.clone();
        if let Ok(t) = std::thread::Builder::new().name("wm-control-input".into()).spawn(move || hooks::run(s, rtx)) {
            threads.push(t);
            let _ = rrx.recv_timeout(Duration::from_millis(500));
        }
        let s = sh.clone();
        if let Ok(t) = std::thread::Builder::new().name("wm-control-watchdog".into()).spawn(move || watchdog(s)) {
            threads.push(t);
        }
        *sh.threads.lock() = threads;
        Arc::new(Controller { _private: (), sh })
    }

    pub fn status(&self) -> Status {
        self.sh.status()
    }

    /// Enter/extend the lease for a desktop tool call. Shows the border (waits
    /// until it is visibly shown, <= 50 ms) and arms input suppression.
    /// Errors are GateError with the JSON contract of spec-control §2.4.
    pub fn begin_call(&self, tool: &str) -> Result<CallToken, GateError> {
        let _ = tool;
        self.sh.begin_call()
    }

    /// End of a desktop tool call; lease_until = now + lease_secs when no calls remain.
    pub fn end_call(&self, token: CallToken) {
        self.sh.end_call(token.generation);
    }

    /// Gate for input code during the current call (checkpoint / steps / holds / pointer).
    /// Steps are counted per call token and reported as executed_steps on preemption.
    pub fn gate(&self, token: &CallToken) -> Arc<dyn Gate> {
        let mut g = self.sh.cur_gate.lock();
        match &*g {
            Some(x) if x.generation == token.generation => x.clone(),
            _ => {
                let x = Arc::new(CallGate {
                    sh: Arc::downgrade(&self.sh),
                    generation: token.generation,
                    steps: AtomicU32::new(0),
                });
                *g = Some(x.clone());
                x
            }
        }
    }

    /// Brightness pulse on the border (screenshot taken). Never hides the border. Non-blocking.
    pub fn capture_pulse(&self) {
        if let Some(o) = &self.sh.overlay {
            o.send(Cmd::Pulse);
        }
    }

    /// True when the startup self-test proved overlay windows are excluded from
    /// capture (WDA_EXCLUDEFROMCAPTURE works); the capture path then never hides them.
    pub fn affinity_ok(&self) -> bool {
        self.sh.overlay.as_ref().is_some_and(|o| o.affinity_ok(Duration::from_millis(400)))
    }

    /// End the lease now (border fades out, input released) — Control action=release.
    pub fn release(&self) {
        self.sh.release();
    }

    /// Subscribe to USER_CONTROL / AI_CONTROL_AVAILABLE events (batched 20 ms,
    /// ordered by generation). Callback must not block.
    pub fn subscribe(&self, cb: Box<dyn Fn(ControlEvent) + Send + Sync>) {
        self.sh.subs.lock().push(cb);
    }

    /// Stop threads, unhook, release holds, hide overlay.
    pub fn shutdown(&self) {
        let sh = &self.sh;
        if sh.stop.swap(true, AcqRel) {
            return;
        }
        sh.fast.fail_open();
        syscursor::restore();
        hooks::quit(sh.input_tid.load(Acquire));
        *sh.wd.0.lock() = true;
        sh.wd.1.notify_all();
        if let Some(o) = &sh.overlay {
            o.stop();
        }
        let mut fx = Vec::new();
        {
            let mut c = sh.core.lock();
            c.set_state(&sh.fast, St::Unavailable, now_ns(), &mut fx);
        }
        for e in fx {
            if let Effect::Release(k) = e {
                send_ups(&k);
            }
        }
        *sh.notify_tx.lock() = None;
        let threads = std::mem::take(&mut *sh.threads.lock());
        for t in threads {
            let _ = t.join();
        }
        if let Some(o) = &sh.overlay {
            let end = std::time::Instant::now() + Duration::from_millis(500);
            while o.alive.load(Acquire) && std::time::Instant::now() < end {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    // -------------------------------------------------------------- additions

    /// Hooks, suppression and overlay timings (benches, Control status details).
    pub fn diagnostics(&self) -> Diagnostics {
        let sh = &self.sh;
        Diagnostics {
            suppressing: sh.fast.swallowing(now_ns()),
            hooks_installed: sh.hooks_ok.load(Acquire),
            hook_rotations: sh.rotations.load(Relaxed),
            overlay: sh.overlay.as_ref().map(|o| o.stats()),
            overlay_hwnds: sh.overlay.as_ref().map(|o| o.hwnds()).unwrap_or_default(),
        }
    }

    /// Feed a synthetic *physical* event through the real hook decision code
    /// (tests only). Returns whether a hook would have swallowed it.
    #[doc(hidden)]
    pub fn simulate(&self, ev: SimInput) -> bool {
        let sh = &self.sh;
        let now = now_ns();
        let (swallow, ev) = match ev {
            SimInput::Move { x, y } => {
                let (s, e) = hooks::mouse_decide(&sh.fast, now, state::WM_MOUSEMOVE, x, y, 0);
                (s, Some(e))
            }
            SimInput::Key { vk, down } => hooks::key_decide(&sh.fast, now, vk, down),
            SimInput::Raw { dx, dy } => {
                sh.fast.last_physical.store(now, Release);
                let s = sh.fast.swallowing(now);
                if s {
                    sh.fast.fast_pending.store(true, Release);
                    sh.fast.ledger_blocked.store(true, Release);
                }
                (false, Some(Ev::Raw { dev: 1, dx, dy }))
            }
        };
        if let Some(e) = ev {
            let _ = sh.test_tx.send(e);
            sh.wake_input();
        }
        swallow
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.shutdown();
    }
}
