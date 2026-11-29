//! Shared foundation for the Rust Windows MCP: geometry, process/DPI init,
//! monitor and top-level window enumeration, the input gate contract used by
//! the control lease, fuzzy matching, text cleanup and small utilities.
//!
//! Every coordinate in this workspace is a physical virtual-desktop pixel
//! (the process is per-monitor DPI aware v2).

pub mod fuzzy;
pub mod gate;
pub mod geom;
pub mod text;
pub mod util;
pub mod win;

pub use gate::{Gate, GateError, HoldKind, NoGate, PointerEvent};
pub use geom::{Point, Rect};
pub use util::Stopwatch;
pub use win::{Monitor, WinState, WindowInfo};
