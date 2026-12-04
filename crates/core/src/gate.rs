//! Contract between input-producing code (wm-input, tool handlers) and the
//! control lease (wm-control). Input code calls `checkpoint()` before every
//! logical step and `record_step()` after it, registers held keys/buttons
//! through `hold_begin`/`hold_end`, and reports pointer activity through
//! `pointer()` so the overlay can animate the AI arrow.

use crate::geom::Point;

#[derive(Clone, Debug)]
pub struct GateError {
    /// Machine code: USER_CONTROL, TAKEOVER_PENDING, CONTROL_UNAVAILABLE,
    /// PHYSICAL_INPUT_HELD, CONTROL_PREEMPTED.
    pub code: String,
    /// Full JSON text returned to the model as the tool error,
    /// e.g. `{"code":"CONTROL_PREEMPTED","status":{...,"executed_steps":3}}`.
    pub json: String,
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.json)
    }
}
impl std::error::Error for GateError {}

/// What an injected hold is, so the controller can release it on its own
/// (takeover, fault) without calling back into the tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldKind {
    /// Virtual-key code (e.g. VK_SHIFT=0x10, VK_CONTROL=0x11).
    Key(u16),
    /// Mouse button: 0=left, 1=right, 2=middle.
    Mouse(u8),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerEvent {
    /// The AI moved the real cursor to `p` (hover / move / scroll target).
    Move(Point),
    /// The AI clicked at `p` with `button` (0=left,1=right,2=middle), `count` clicks.
    Click { p: Point, button: u8, count: u8 },
    /// Drag started at `from`, ends at `to` after `ms` milliseconds.
    Drag { from: Point, to: Point, ms: u64 },
}

pub trait Gate: Send + Sync {
    /// Fails if the AI no longer owns input (user took over, fault, ...).
    fn checkpoint(&self) -> Result<(), GateError>;
    /// Count one executed input step (reported as executed_steps on preemption).
    fn record_step(&self);
    /// Register an injected hold BEFORE sending its down event.
    fn hold_begin(&self, id: &'static str, kind: HoldKind) -> Result<(), GateError>;
    /// Unregister a hold; returns true if the injected up event should be sent
    /// (false when the user's own physical down for that key reached the app).
    fn hold_end(&self, id: &'static str) -> bool;
    /// Visual feedback hook (AI pointer animation). Must never block.
    fn pointer(&self, ev: PointerEvent);
    /// Glide the AI pointer to `p` and return once it is there, so the real input that follows
    /// lands under it. Fails like `checkpoint` if control is lost while waiting. Without an
    /// animated pointer it returns at once.
    fn approach(&self, _p: Point) -> Result<(), GateError> {
        Ok(())
    }
    /// Whether the AI pointer is animated, so drags should run at a visible, human pace.
    fn animated(&self) -> bool {
        false
    }
}

/// Gate that allows everything (tests, examples, non-lease tools).
pub struct NoGate;

impl Gate for NoGate {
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
