//! Control lease state machine (spec-control §2.1-2.3, §2.7) without any
//! Win32 calls, so it is unit-testable. Hook callbacks only touch `Fast`
//! (atomics); everything else lives in `Core` behind one mutex.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::*};
use std::time::Instant;

use serde::Serialize;
use wm_core::{GateError, HoldKind};

use crate::{ControlEvent, Status};

/// Monotonic nanoseconds. Offset so that 0 ("never") is far in the past.
pub(crate) fn now_ns() -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1_000_000_000_000
}

pub(crate) const MS: u64 = 1_000_000;
pub(crate) const SEC: u64 = 1_000_000_000;
/// Suppression is valid only this long after the last watchdog renewal.
pub(crate) const DEADLINE_NS: u64 = SEC;
/// A held key auto-repeats; no physical event for this long means the
/// pressed-key bits are stale (missed up, e.g. secure desktop).
pub(crate) const KEY_HEAL_NS: u64 = 1_500 * MS;

// ------------------------------------------------------------------ atomics

#[derive(Default)]
pub(crate) struct Bits256([AtomicU64; 4]);

impl Bits256 {
    pub fn set(&self, i: u8, on: bool) {
        let (w, b) = ((i >> 6) as usize, 1u64 << (i & 63));
        if on {
            self.0[w].fetch_or(b, Relaxed);
        } else {
            self.0[w].fetch_and(!b, Relaxed);
        }
    }
    pub fn test(&self, i: u8) -> bool {
        self.0[(i >> 6) as usize].load(Relaxed) & (1u64 << (i & 63)) != 0
    }
    pub fn any(&self) -> bool {
        self.0.iter().any(|w| w.load(Relaxed) != 0)
    }
    pub fn clear(&self) {
        for w in &self.0 {
            w.store(0, Relaxed);
        }
    }
    pub fn copy_from(&self, o: &Bits256) {
        for (a, b) in self.0.iter().zip(&o.0) {
            a.fetch_or(b.load(Relaxed), Relaxed);
        }
    }
}

/// State shared with the LL hook callbacks: atomics only.
pub(crate) struct Fast {
    pub suppress: AtomicBool,
    pub deadline: AtomicU64,
    pub emergency: AtomicBool,
    pub fast_takeover: AtomicBool,
    pub fast_pending: AtomicBool,
    pub ledger_blocked: AtomicBool,
    pub last_physical: AtomicU64,
    /// Physical keys held (VK), physical buttons held (bit 0=L 1=R 2=M 3=X1 4=X2).
    pub pressed: Bits256,
    pub mouse_down: AtomicU8,
    /// Physical downs that reached applications (not swallowed).
    pub delivered: Bits256,
    pub delivered_mouse: AtomicU8,
    /// Takeover chord keys: swallowed until released.
    pub quarantine: Bits256,
    /// Is this mouse button (bit index) physically down? (GetAsyncKeyState; stub in tests)
    pub button_down: fn(u8) -> bool,
}

impl Fast {
    pub fn new(button_down: fn(u8) -> bool) -> Self {
        Fast {
            suppress: AtomicBool::new(false),
            deadline: AtomicU64::new(0),
            emergency: AtomicBool::new(false),
            fast_takeover: AtomicBool::new(false),
            fast_pending: AtomicBool::new(false),
            ledger_blocked: AtomicBool::new(true),
            last_physical: AtomicU64::new(0),
            pressed: Bits256::default(),
            mouse_down: AtomicU8::new(0),
            delivered: Bits256::default(),
            delivered_mouse: AtomicU8::new(0),
            quarantine: Bits256::default(),
            button_down,
        }
    }
    /// The hooks swallow physical input right now.
    #[inline]
    pub fn swallowing(&self, now: u64) -> bool {
        self.suppress.load(Acquire) && !self.emergency.load(Acquire) && now <= self.deadline.load(Acquire)
    }
    /// Stop swallowing at once and invalidate the lease. Safe in a hook.
    pub fn fail_open(&self) {
        self.suppress.store(false, Release);
        self.deadline.store(0, Release);
        self.ledger_blocked.store(true, Release);
        self.emergency.store(true, Release);
    }
    pub fn held(&self) -> bool {
        self.pressed.any() || self.mouse_down.load(Relaxed) != 0
    }
    /// Clear stale held bits (missed key/button ups).
    pub fn heal(&self, now: u64) {
        if self.pressed.any() && now.saturating_sub(self.last_physical.load(Relaxed)) > KEY_HEAL_NS {
            self.pressed.clear();
            self.quarantine.clear();
        }
        let m = self.mouse_down.load(Relaxed);
        if m != 0 {
            let mut keep = 0u8;
            for b in 0..5u8 {
                if m & (1 << b) != 0 && (self.button_down)(b) {
                    keep |= 1 << b;
                }
            }
            self.mouse_down.store(keep, Relaxed);
        }
    }
    /// Did the user's own physical down for this hold reach the app?
    pub fn physical_delivered(&self, k: HoldKind) -> bool {
        match k {
            HoldKind::Key(vk) => {
                let vk = (vk & 0xFF) as u8;
                let alias: &[u8] = match vk {
                    0x10 => &[0xA0, 0xA1],
                    0x11 => &[0xA2, 0xA3],
                    0x12 => &[0xA4, 0xA5],
                    0xA0 | 0xA1 => &[0x10],
                    0xA2 | 0xA3 => &[0x11],
                    0xA4 | 0xA5 => &[0x12],
                    _ => &[],
                };
                self.delivered.test(vk) || alias.iter().any(|&a| self.delivered.test(a))
            }
            HoldKind::Mouse(b) => b < 8 && self.delivered_mouse.load(Relaxed) & (1 << b) != 0,
        }
    }
}

// ------------------------------------------------------------------ events

pub(crate) const WM_MOUSEMOVE: u32 = 0x200;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Ev {
    /// Physical key; `delivered` = the hook passed it to applications.
    Key { down: bool, delivered: bool },
    /// Takeover chord Ctrl+Alt+Shift+Backspace.
    Hotkey,
    /// Physical mouse message at (x,y). `active` = button down or wheel.
    Point { x: i32, y: i32, msg: u32, active: bool, delivered: bool },
    /// Relative raw mouse motion from a real device.
    Raw { dev: isize, dx: i32, dy: i32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum St {
    Unavailable,
    Ready,
    User,
    Ai,
    Pending,
}

impl St {
    pub fn as_str(self) -> &'static str {
        match self {
            St::Unavailable => "unavailable",
            St::Ready => "ready",
            St::User => "user",
            St::Ai => "ai",
            St::Pending => "takeover_pending",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Cfg {
    pub block_input: bool,
    pub overlay: bool,
    pub lease_ns: u64,
    pub cooldown_ns: u64,
    pub px: f64,
    pub units: f64,
}

#[derive(Clone, Debug)]
pub(crate) struct Hold {
    pub id: &'static str,
    pub kind: HoldKind,
    /// The controller already sent (or skipped) the up on its own.
    pub released: bool,
}

pub(crate) enum Effect {
    /// Tell the overlay about a new state (generation-tagged).
    Overlay(St, u64),
    Notify(ControlEvent),
    /// Send injected ups for these holds (already filtered for delivered downs).
    Release(Vec<HoldKind>),
}

pub(crate) struct Core {
    pub cfg: Cfg,
    pub state: St,
    pub generation: u64,
    /// The border is visibly shown for this generation: suppression may arm.
    pub armed: bool,
    stamp: u64,
    pub active_calls: u32,
    pub lease_until: u64,
    /// Control action=release while a call is running: no lease hold after it.
    pub end_now: bool,
    pub last_user: u64,
    last_move: u64,
    origin: Option<(i32, i32)>,
    raw_dev: isize,
    raw_acc: (i64, i64),
    pub holds: Vec<Hold>,
}

impl Core {
    pub fn new(cfg: Cfg) -> Self {
        Core {
            cfg,
            state: St::Unavailable,
            generation: 0,
            armed: false,
            stamp: 0,
            active_calls: 0,
            lease_until: 0,
            end_now: false,
            last_user: 0,
            last_move: 0,
            origin: None,
            raw_dev: 0,
            raw_acc: (0, 0),
            holds: Vec::new(),
        }
    }

    /// The state the outside world sees (§2.1).
    pub fn reported(&self, f: &Fast) -> St {
        if f.fast_takeover.load(Acquire) {
            St::User
        } else if f.fast_pending.load(Acquire) && self.state == St::Ai {
            St::Pending
        } else {
            self.state
        }
    }

    pub fn status(&self, f: &Fast, now: u64) -> Status {
        let st = self.reported(f);
        let wait = if st == St::User {
            let last = self.last_user.max(f.last_physical.load(Relaxed));
            let w = (last + self.cfg.cooldown_ns).saturating_sub(now) as f64 / SEC as f64;
            (w * 1000.0).ceil() / 1000.0
        } else {
            0.0
        };
        Status { state: st.as_str().into(), generation: self.generation, wait_seconds: wait }
    }

    pub fn update_suppress(&self, f: &Fast, now: u64) {
        let s = self.state == St::Ai
            && self.armed
            && self.cfg.block_input
            && !f.emergency.load(Acquire)
            && !f.fast_takeover.load(Acquire);
        f.deadline.store(if s { now + DEADLINE_NS } else { 0 }, Release);
        f.suppress.store(s, Release);
    }

    pub fn set_state(&mut self, f: &Fast, new: St, now: u64, fx: &mut Vec<Effect>) {
        if new == self.state {
            return;
        }
        let old = self.state;
        self.state = new;
        self.generation += 1;
        if new != St::Ai {
            f.ledger_blocked.store(true, Release);
        }
        self.armed = new == St::Ai && !self.cfg.overlay;
        if self.armed {
            f.ledger_blocked.store(false, Release);
        }
        self.stamp = f.last_physical.load(Acquire);
        self.origin = None;
        self.raw_dev = 0;
        self.raw_acc = (0, 0);
        if new != St::Pending {
            f.fast_pending.store(false, Release);
        }
        self.update_suppress(f, now);
        fx.push(Effect::Overlay(new, self.generation));
        if new != St::Ai {
            let kinds = self.release_holds(f);
            if !kinds.is_empty() {
                fx.push(Effect::Release(kinds));
            }
        }
        let event = match (old, new) {
            (St::Ready | St::Ai | St::Pending, St::User) => Some("USER_CONTROL"),
            (St::User, St::Ready) => Some("AI_CONTROL_AVAILABLE"),
            _ => None,
        };
        if let Some(e) = event {
            fx.push(Effect::Notify(ControlEvent { event: e.into(), status: self.status(f, now) }));
        }
    }

    /// Mark every live hold released; returns the kinds whose up must be injected.
    pub fn release_holds(&mut self, f: &Fast) -> Vec<HoldKind> {
        let mut out = Vec::new();
        for h in self.holds.iter_mut().filter(|h| !h.released) {
            h.released = true;
            if !f.physical_delivered(h.kind) {
                out.push(h.kind);
            }
        }
        out
    }

    fn to_user(&mut self, f: &Fast, now: u64, fx: &mut Vec<Effect>) {
        self.last_user = now;
        self.set_state(f, St::User, now, fx);
    }

    /// Timer-driven transitions (§2.2).
    pub fn tick(&mut self, f: &Fast, now: u64, fx: &mut Vec<Effect>) {
        let last_phys = f.last_physical.load(Acquire);
        let cd = self.cfg.cooldown_ns;
        match self.state {
            St::Ready if now.saturating_sub(last_phys) < cd && last_phys > self.stamp => {
                self.last_user = last_phys;
                self.set_state(f, St::User, now, fx);
            }
            St::User => {
                if f.held() {
                    f.heal(now);
                }
                if !f.held() && now.saturating_sub(self.last_user.max(last_phys)) >= cd {
                    self.set_state(f, St::Ready, now, fx);
                }
            }
            St::Pending => {
                if f.mouse_down.load(Relaxed) != 0 {
                    f.heal(now);
                }
                if f.mouse_down.load(Relaxed) == 0 && now.saturating_sub(self.last_move) >= cd {
                    let next = if self.active_calls > 0 || now < self.lease_until { St::Ai } else { St::Ready };
                    self.set_state(f, next, now, fx);
                }
            }
            St::Ai if self.active_calls == 0 && now >= self.lease_until => {
                if now.saturating_sub(last_phys) < cd && last_phys > self.stamp {
                    self.last_user = last_phys;
                    self.set_state(f, St::User, now, fx);
                } else {
                    self.set_state(f, St::Ready, now, fx);
                }
            }
            _ => {}
        }
    }

    /// When the next timer transition is due (None = only events can change state).
    pub fn next_wake(&self, f: &Fast) -> Option<u64> {
        let cd = self.cfg.cooldown_ns;
        match self.state {
            St::User if f.held() => Some(f.last_physical.load(Relaxed) + KEY_HEAL_NS + MS),
            St::User => Some(self.last_user.max(f.last_physical.load(Relaxed)) + cd),
            St::Pending => Some(self.last_move + cd),
            St::Ai if self.active_calls == 0 => Some(self.lease_until),
            _ => None,
        }
    }

    /// Physical input event (§2.2 event table). Improvement over the Python:
    /// a physical key/button/wheel that reached an app while the AI owns the
    /// lease (block_input=false, or during takeover_pending) hands control to
    /// the user instead of being ignored.
    pub fn handle(&mut self, f: &Fast, ev: Ev, now: u64, fx: &mut Vec<Effect>) {
        match (self.state, ev) {
            (St::Unavailable, _) => {}
            (St::Ai | St::Pending, Ev::Hotkey) => {
                f.fast_takeover.store(false, Release);
                self.to_user(f, now, fx);
            }
            (_, Ev::Hotkey) => f.fast_takeover.store(false, Release),
            (St::Ready | St::User, _) => self.to_user(f, now, fx),
            (St::Ai, _) if !self.armed => self.to_user(f, now, fx),
            (St::Ai | St::Pending, Ev::Key { down: true, delivered: true }) => self.to_user(f, now, fx),
            (St::Ai | St::Pending, Ev::Key { .. }) => {}
            (St::Ai | St::Pending, Ev::Point { active: true, delivered: true, .. }) => self.to_user(f, now, fx),
            (St::Ai | St::Pending, Ev::Point { x, y, msg, .. }) => {
                if msg == WM_MOUSEMOVE {
                    self.candidate(f, now, fx);
                    match self.origin {
                        None => self.origin = Some((x, y)),
                        Some((ox, oy)) => {
                            if (((x - ox) as f64).powi(2) + ((y - oy) as f64).powi(2)).sqrt() >= self.cfg.px {
                                self.to_user(f, now, fx);
                            }
                        }
                    }
                }
            }
            (St::Ai | St::Pending, Ev::Raw { dev, dx, dy }) => {
                self.candidate(f, now, fx);
                if dev != self.raw_dev {
                    self.raw_dev = dev;
                    self.raw_acc = (0, 0);
                }
                self.raw_acc.0 += dx as i64;
                self.raw_acc.1 += dy as i64;
                let d = ((self.raw_acc.0 as f64).powi(2) + (self.raw_acc.1 as f64).powi(2)).sqrt();
                if d >= self.cfg.units {
                    self.to_user(f, now, fx);
                }
            }
        }
    }

    fn candidate(&mut self, f: &Fast, now: u64, fx: &mut Vec<Effect>) {
        if self.state == St::Ai {
            let (o, d, r) = (self.origin, self.raw_dev, self.raw_acc);
            self.set_state(f, St::Pending, now, fx);
            // set_state cleared the accumulators; the event that caused the
            // transition still counts toward the takeover distance.
            (self.origin, self.raw_dev, self.raw_acc) = (o, d, r);
        }
        self.last_move = now;
    }

    /// The border for `generation` is visibly shown: arm suppression (§2.3 arm_visible).
    pub fn arm(&mut self, f: &Fast, generation: u64, now: u64) -> bool {
        if self.state != St::Ai || self.generation != generation {
            return false;
        }
        if self.armed {
            return true;
        }
        if f.last_physical.load(Acquire) != self.stamp
            || f.held()
            || f.fast_takeover.load(Acquire)
            || f.fast_pending.load(Acquire)
            || f.emergency.load(Acquire)
        {
            return false;
        }
        self.armed = true;
        f.ledger_blocked.store(false, Release);
        self.update_suppress(f, now);
        true
    }

    /// Per-step checkpoint (§2.3): Ok or the error code.
    pub fn check(&self, f: &Fast, generation: u64) -> Result<(), &'static str> {
        if f.fast_takeover.load(Acquire) || f.fast_pending.load(Acquire) || f.emergency.load(Acquire) {
            return Err("CONTROL_PREEMPTED");
        }
        if self.state == St::Ai && self.generation == generation && self.armed {
            Ok(())
        } else {
            Err("CONTROL_PREEMPTED")
        }
    }

    /// begin_call refusal code for the current state, if any (§2.3 step 5).
    pub fn refuse(&self, f: &Fast) -> Option<&'static str> {
        if f.held() {
            return Some("PHYSICAL_INPUT_HELD");
        }
        if f.emergency.load(Acquire) || self.state == St::Unavailable {
            return Some("CONTROL_UNAVAILABLE");
        }
        if f.fast_takeover.load(Acquire) || self.state == St::User {
            return Some("USER_CONTROL");
        }
        if f.fast_pending.load(Acquire) || self.state == St::Pending {
            return Some("TAKEOVER_PENDING");
        }
        None
    }

    /// Code for a preemption seen as a ledger refusal (§2.4 InputUnavailable mapping).
    pub fn preempt_code(&self) -> &'static str {
        if self.state == St::Unavailable { "CONTROL_UNAVAILABLE" } else { "CONTROL_PREEMPTED" }
    }
}

// ------------------------------------------------------------------ errors

#[derive(Serialize)]
struct ErrStatus<'a> {
    state: &'a str,
    generation: u64,
    wait_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    executed_steps: Option<u32>,
}

#[derive(Serialize)]
struct ErrBody<'a> {
    code: &'a str,
    status: ErrStatus<'a>,
}

/// GateError with the JSON contract of spec-control §2.4.
pub(crate) fn gate_error(code: &str, st: &Status, steps: Option<u32>) -> GateError {
    let body = ErrBody {
        code,
        status: ErrStatus {
            state: &st.state,
            generation: st.generation,
            wait_seconds: st.wait_seconds,
            executed_steps: steps,
        },
    };
    GateError { code: code.into(), json: serde_json::to_string(&body).unwrap_or_default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Cfg {
        Cfg { block_input: true, overlay: true, lease_ns: 15 * SEC, cooldown_ns: 300 * MS, px: 120.0, units: 120.0 }
    }
    fn setup() -> (Core, Fast, u64) {
        let f = Fast::new(|_| false);
        let mut c = Core::new(cfg());
        let mut fx = vec![];
        let t = now_ns();
        c.set_state(&f, St::Ready, t, &mut fx);
        (c, f, t)
    }
    fn begin(c: &mut Core, f: &Fast, t: u64) -> u64 {
        let mut fx = vec![];
        assert_eq!(c.refuse(f), None);
        f.ledger_blocked.store(false, Relaxed);
        c.set_state(f, St::Ai, t, &mut fx);
        c.active_calls += 1;
        assert!(c.arm(f, c.generation, t));
        c.generation
    }

    #[test]
    fn lease_lifecycle() {
        let (mut c, f, t) = setup();
        let g = begin(&mut c, &f, t);
        assert!(f.swallowing(t));
        assert!(c.check(&f, g).is_ok());
        c.active_calls -= 1;
        c.lease_until = t + c.cfg.lease_ns;
        let mut fx = vec![];
        c.tick(&f, t + 14 * SEC, &mut fx);
        assert_eq!(c.state, St::Ai);
        c.tick(&f, t + 15 * SEC, &mut fx);
        assert_eq!(c.state, St::Ready);
        assert!(!f.swallowing(t + 15 * SEC));
        assert!(c.check(&f, g).is_err());
    }

    #[test]
    fn deadline_fails_open() {
        let (mut c, f, t) = setup();
        begin(&mut c, &f, t);
        assert!(f.swallowing(t + DEADLINE_NS));
        assert!(!f.swallowing(t + DEADLINE_NS + 1), "no renewal -> fail open");
    }

    #[test]
    fn takeover_by_motion() {
        let (mut c, f, t) = setup();
        let g = begin(&mut c, &f, t);
        let mut fx = vec![];
        c.handle(&f, Ev::Point { x: 100, y: 100, msg: WM_MOUSEMOVE, active: false, delivered: false }, t, &mut fx);
        assert_eq!(c.state, St::Pending);
        assert!(!f.swallowing(t), "pending turns suppression off");
        assert!(c.check(&f, g).is_err());
        c.handle(&f, Ev::Point { x: 150, y: 100, msg: WM_MOUSEMOVE, active: false, delivered: true }, t, &mut fx);
        assert_eq!(c.state, St::Pending);
        // settle: back to ai while the call is active, with a new generation
        c.tick(&f, t + 300 * MS, &mut fx);
        assert_eq!(c.state, St::Ai);
        assert!(c.generation > g);
        assert!(!c.armed, "re-arms only after the overlay acks");
        c.handle(&f, Ev::Point { x: 100, y: 100, msg: WM_MOUSEMOVE, active: false, delivered: false }, t, &mut fx);
        assert_eq!(c.state, St::User, "input while unarmed -> user");
        assert!(fx.iter().any(|e| matches!(e, Effect::Notify(ev) if ev.event == "USER_CONTROL")));
    }

    #[test]
    fn takeover_distance_and_raw() {
        let (mut c, f, t) = setup();
        begin(&mut c, &f, t);
        let mut fx = vec![];
        c.handle(&f, Ev::Point { x: 0, y: 0, msg: WM_MOUSEMOVE, active: false, delivered: false }, t, &mut fx);
        c.handle(&f, Ev::Point { x: 80, y: 90, msg: WM_MOUSEMOVE, active: false, delivered: true }, t, &mut fx);
        assert_eq!(c.state, St::User);
        let (mut c, f, t) = setup();
        begin(&mut c, &f, t);
        for _ in 0..3 {
            c.handle(&f, Ev::Raw { dev: 7, dx: 30, dy: 0 }, t, &mut fx);
        }
        assert_eq!(c.state, St::Pending);
        c.handle(&f, Ev::Raw { dev: 9, dx: 100, dy: 0 }, t, &mut fx);
        assert_eq!(c.state, St::Pending, "a different device resets the accumulator");
        c.handle(&f, Ev::Raw { dev: 9, dx: 30, dy: 0 }, t, &mut fx);
        assert_eq!(c.state, St::User);
    }

    #[test]
    fn hotkey_and_refusals() {
        let (mut c, f, t) = setup();
        begin(&mut c, &f, t);
        f.fast_takeover.store(true, Relaxed);
        assert_eq!(c.reported(&f), St::User);
        let mut fx = vec![];
        c.handle(&f, Ev::Hotkey, t, &mut fx);
        assert_eq!(c.state, St::User);
        assert!(!f.fast_takeover.load(Relaxed));
        assert_eq!(c.refuse(&f), Some("USER_CONTROL"));
        let st = c.status(&f, t);
        assert!(st.wait_seconds > 0.0 && st.wait_seconds <= 0.3, "real cooldown, not 10 s");
        c.tick(&f, t + 300 * MS, &mut fx);
        assert_eq!(c.state, St::Ready);
        assert!(fx.iter().any(|e| matches!(e, Effect::Notify(ev) if ev.event == "AI_CONTROL_AVAILABLE")));
        f.mouse_down.store(1, Relaxed);
        assert_eq!(c.refuse(&f), Some("PHYSICAL_INPUT_HELD"));
    }

    #[test]
    fn delivered_input_in_lease_goes_to_user() {
        let (mut c, f, t) = setup();
        begin(&mut c, &f, t);
        let mut fx = vec![];
        c.handle(&f, Ev::Key { down: true, delivered: false }, t, &mut fx);
        assert_eq!(c.state, St::Ai, "swallowed keys do not change state");
        c.handle(&f, Ev::Key { down: true, delivered: true }, t, &mut fx);
        assert_eq!(c.state, St::User);
    }

    #[test]
    fn ledger_release_rules() {
        let (mut c, f, t) = setup();
        begin(&mut c, &f, t);
        c.holds.push(Hold { id: "key:shift", kind: HoldKind::Key(0x10), released: false });
        c.holds.push(Hold { id: "mouse:left", kind: HoldKind::Mouse(0), released: false });
        f.delivered.set(0xA0, true); // user's own LShift reached the app
        let mut fx = vec![];
        c.set_state(&f, St::User, t, &mut fx);
        let rel: Vec<_> = fx.iter().filter_map(|e| if let Effect::Release(k) = e { Some(k.clone()) } else { None }).collect();
        assert_eq!(rel, vec![vec![HoldKind::Mouse(0)]], "no injected up for a delivered physical down");
        assert!(c.holds.iter().all(|h| h.released));
        assert!(f.ledger_blocked.load(Relaxed));
    }

    #[test]
    fn heal_stale_keys() {
        let (c, f, t) = setup();
        f.pressed.set(0x41, true);
        f.last_physical.store(t, Relaxed);
        f.heal(t + SEC);
        assert!(f.pressed.any());
        f.heal(t + 2 * SEC);
        assert!(!f.pressed.any());
        drop(c);
    }

    #[test]
    fn error_json_shape() {
        let st = Status { state: "user".into(), generation: 4, wait_seconds: 0.25 };
        let e = gate_error("CONTROL_PREEMPTED", &st, Some(3));
        assert_eq!(
            e.json,
            r#"{"code":"CONTROL_PREEMPTED","status":{"state":"user","generation":4,"wait_seconds":0.25,"executed_steps":3}}"#
        );
        assert_eq!(e.code, "CONTROL_PREEMPTED");
    }
}
