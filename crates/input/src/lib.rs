//! Input injection via SendInput batches. CONTRACT FILE: keep the public
//! signatures; implementation details are free.
//!
//! Rules: one SendInput call per logical action; MOVE|ABSOLUTE|VIRTUALDESK
//! normalisation `nx = round((x-vleft)*65535/max(vw-1,1))`; every pointer
//! target validated against the virtual screen (reject, never clamp:
//! "Coordinates (x,y) are outside the desktop bounds x=l..r, y=t..b");
//! `gate.checkpoint()` before and `gate.record_step()` after each logical step;
//! held keys/buttons through `gate.hold_begin/hold_end`; `gate.pointer(..)` for
//! the AI arrow. No fixed sleeps except the documented tiny settles.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::GetLastError;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
};
use wm_core::geom::{glide_ms, human_ease};
use wm_core::{Gate, HoldKind, Point, PointerEvent, Rect};

pub mod clipboard;
mod keys;

/// `dwExtraInfo` stamped on every event we inject ("WMCP"), so hooks can
/// tell AI input apart from other injected input.
pub const INJECT_TAG: usize = 0x574D_4350;

/// Maximum characters per SendInput batch in `type_text`.
pub const TYPE_BATCH_CHARS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "left" => Ok(Button::Left),
            "right" => Ok(Button::Right),
            "middle" => Ok(Button::Middle),
            o => anyhow::bail!("button must be left, right or middle (got {o:?})"),
        }
    }
    pub fn index(&self) -> u8 {
        match self {
            Button::Left => 0,
            Button::Right => 1,
            Button::Middle => 2,
        }
    }
    fn flags(&self) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
        match self {
            Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        }
    }
}

/// Settle after a click before keyboard input, ms (env WINMCP_SETTLE_MS, default 12).
pub fn settle_ms() -> u64 {
    wm_core::util::env_u64("WINMCP_SETTLE_MS", 12)
}

fn check_point(p: Point, v: Rect) -> anyhow::Result<()> {
    if v.contains(p) {
        return Ok(());
    }
    anyhow::bail!(
        "Coordinates ({},{}) are outside the desktop bounds x={}..{}, y={}..{}",
        p.x,
        p.y,
        v.left,
        v.right - 1,
        v.top,
        v.bottom - 1
    )
}

/// Err(text) if `p` is outside the virtual screen.
pub fn validate_point(p: Point) -> anyhow::Result<()> {
    check_point(p, wm_core::win::virtual_screen())
}

/// Absolute VIRTUALDESK coordinates for `p` on virtual screen `v`.
pub fn normalize(p: Point, v: Rect) -> (i32, i32) {
    let nx = ((p.x - v.left) as f64 * 65535.0 / (v.width() - 1).max(1) as f64).round() as i32;
    let ny = ((p.y - v.top) as f64 * 65535.0 / (v.height() - 1).max(1) as f64).round() as i32;
    (nx, ny)
}

fn mouse(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: INJECT_TAG },
        },
    }
}

fn abs_move(p: Point, v: Rect, extra: MOUSE_EVENT_FLAGS) -> INPUT {
    let (nx, ny) = normalize(p, v);
    mouse(nx, ny, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | extra, 0)
}

/// One SendInput call; error if the system injected fewer events (UIPI,
/// secure desktop, locked workstation).
fn send(events: &[INPUT]) -> anyhow::Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let n = unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) } as usize;
    if n != events.len() {
        let err = unsafe { GetLastError() };
        anyhow::bail!(
            "SendInput injected {n}/{} events (error {}): input is blocked, e.g. the target window runs as \
             administrator, a UAC/secure desktop is shown, or the session is locked",
            events.len(),
            err.0
        );
    }
    Ok(())
}

fn gate_err(e: wm_core::GateError) -> anyhow::Error {
    anyhow::Error::new(e)
}

/// Move the real cursor (single absolute move event), once the AI pointer has got there.
pub fn move_to(gate: &dyn Gate, p: Point) -> anyhow::Result<()> {
    let v = wm_core::win::virtual_screen();
    check_point(p, v)?;
    gate.checkpoint().map_err(gate_err)?;
    gate.approach(p).map_err(gate_err)?;
    send(&[abs_move(p, v, MOUSE_EVENT_FLAGS(0))])?;
    gate.record_step();
    Ok(())
}

fn modifier_vks(modifiers: &[String]) -> anyhow::Result<Vec<u16>> {
    let mut out = Vec::new();
    for m in modifiers {
        for vk in keys::parse(m)? {
            if !out.contains(&vk) {
                out.push(vk);
            }
        }
    }
    Ok(out)
}

/// Click `count` times (0 = hover only) with optional held modifiers
/// (key names as in `parse_keys`, e.g. ["ctrl"]). Move+down+up in one batch;
/// multiple clicks spaced so they register as a double/triple click.
pub fn click(gate: &dyn Gate, p: Point, button: Button, count: u32, modifiers: &[String]) -> anyhow::Result<()> {
    let v = wm_core::win::virtual_screen();
    check_point(p, v)?;
    let mods = modifier_vks(modifiers)?;
    gate.checkpoint().map_err(gate_err)?;
    gate.approach(p).map_err(gate_err)?;
    if count == 0 {
        send(&[abs_move(p, v, MOUSE_EVENT_FLAGS(0))])?;
        gate.record_step();
        return Ok(());
    }
    gate.pointer(PointerEvent::Click { p, button: button.index(), count: count.min(255) as u8 });
    let (down, up) = button.flags();
    let mut ev = Vec::with_capacity(2 + mods.len() * 2 + count as usize * 2);
    ev.push(abs_move(p, v, MOUSE_EVENT_FLAGS(0)));
    for &m in &mods {
        ev.push(keys::key_event(m, false));
    }
    // All clicks in one batch: same position, consecutive timestamps, so the
    // system's double-click test (GetDoubleClickTime, SM_CXDOUBLECLK) passes.
    for _ in 0..count.min(20) {
        ev.push(abs_move(p, v, down));
        ev.push(abs_move(p, v, up));
    }
    for &m in mods.iter().rev() {
        ev.push(keys::key_event(m, true));
    }
    send(&ev)?;
    gate.record_step();
    Ok(())
}

/// Wheel: `notches` > 0. direction "up"|"down"|"left"|"right". Optional point
/// to move to first. Vertical uses MOUSEEVENTF_WHEEL, horizontal MOUSEEVENTF_HWHEEL.
pub fn scroll(gate: &dyn Gate, at: Option<Point>, direction: &str, notches: u32) -> anyhow::Result<()> {
    let (flag, delta) = match direction.trim().to_ascii_lowercase().as_str() {
        "up" => (MOUSEEVENTF_WHEEL, 120),
        "down" => (MOUSEEVENTF_WHEEL, -120),
        "left" => (MOUSEEVENTF_HWHEEL, -120),
        "right" => (MOUSEEVENTF_HWHEEL, 120),
        o => anyhow::bail!("direction must be up, down, left or right (got {o:?})"),
    };
    if notches == 0 {
        anyhow::bail!("wheel_times must be at least 1");
    }
    let v = wm_core::win::virtual_screen();
    if let Some(p) = at {
        check_point(p, v)?;
    }
    gate.checkpoint().map_err(gate_err)?;
    let mut ev = Vec::with_capacity(notches as usize + 1);
    if let Some(p) = at {
        gate.approach(p).map_err(gate_err)?;
        ev.push(abs_move(p, v, MOUSE_EVENT_FLAGS(0)));
    }
    for _ in 0..notches.min(200) {
        ev.push(mouse(0, 0, flag, delta));
    }
    send(&ev)?;
    gate.record_step();
    Ok(())
}

/// Precise sleep until `t` (high-resolution std sleep, then a short spin).
fn sleep_until(t: Instant) {
    let now = Instant::now();
    if t <= now {
        return;
    }
    let d = t - now;
    if d > Duration::from_micros(1500) {
        std::thread::sleep(d - Duration::from_micros(1000));
    }
    while Instant::now() < t {
        std::hint::spin_loop();
    }
}

/// Drag interpolation points (excluding the start, including `to`), one per ~8 ms.
pub fn drag_path(from: Point, to: Point, duration_ms: u64) -> Vec<Point> {
    let steps = (duration_ms / 8).clamp(1, 1250) as usize;
    (1..=steps)
        .map(|i| {
            let t = human_ease(i as f64 / steps as f64);
            Point::new(
                from.x + ((to.x - from.x) as f64 * t).round() as i32,
                from.y + ((to.y - from.y) as f64 * t).round() as i32,
            )
        })
        .collect()
}

/// Left-button drag from `from` to `to` with interpolated MOVE events
/// (button held, hold id "mouse:left"). `duration_ms` None = a human pace when the AI pointer
/// is animated, else a fast ~40 ms.
pub fn drag(gate: &dyn Gate, from: Point, to: Point, duration_ms: Option<u64>) -> anyhow::Result<()> {
    let v = wm_core::win::virtual_screen();
    check_point(from, v)?;
    check_point(to, v)?;
    let animated = gate.animated();
    let paced = if animated { glide_ms(from.dist(to)).round() as u64 } else { 40 };
    let dur = duration_ms.unwrap_or(paced).min(10_000);
    gate.checkpoint().map_err(gate_err)?;
    gate.approach(from).map_err(gate_err)?;
    gate.hold_begin("mouse:left", HoldKind::Mouse(0)).map_err(gate_err)?;
    let release = |p: Point| -> anyhow::Result<()> {
        if gate.hold_end("mouse:left") {
            send(&[abs_move(p, v, MOUSEEVENTF_LEFTUP)])?;
        }
        Ok(())
    };
    if let Err(e) = send(&[abs_move(from, v, MOUSE_EVENT_FLAGS(0)), abs_move(from, v, MOUSEEVENTF_LEFTDOWN)]) {
        let _ = gate.hold_end("mouse:left");
        return Err(e);
    }
    gate.record_step();
    if animated {
        // A hand presses, then starts to pull.
        std::thread::sleep(Duration::from_millis(60));
    }
    gate.pointer(PointerEvent::Drag { from, to, ms: dur });
    let path = drag_path(from, to, dur);
    let t0 = Instant::now();
    let step = Duration::from_micros(dur * 1000 / path.len() as u64);
    let mut last = from;
    for (i, p) in path.iter().enumerate() {
        sleep_until(t0 + step * (i as u32 + 1));
        if let Err(e) = gate.checkpoint() {
            let _ = release(last);
            return Err(gate_err(e));
        }
        if let Err(e) = send(&[abs_move(*p, v, MOUSE_EVENT_FLAGS(0))]) {
            let _ = release(last);
            return Err(e);
        }
        last = *p;
        gate.record_step();
    }
    release(to)?;
    gate.record_step();
    Ok(())
}

/// Type Unicode text with KEYEVENTF_UNICODE in batches (<= 64 chars per
/// SendInput, checkpoint between batches). '\n' -> Enter, '\t' -> Tab, '\r' dropped.
pub fn type_text(gate: &dyn Gate, text: &str) -> anyhow::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let chars: Vec<char> = text.chars().collect();
    let mut ev = Vec::with_capacity(TYPE_BATCH_CHARS * 4);
    for chunk in chars.chunks(TYPE_BATCH_CHARS) {
        ev.clear();
        for &c in chunk {
            keys::char_events(c, &mut ev);
        }
        gate.checkpoint().map_err(gate_err)?;
        send(&ev)?;
        gate.record_step();
    }
    Ok(())
}

/// Paste text through the clipboard (Ctrl+V), restoring the previous clipboard
/// text afterwards only if it still equals `text`.
pub fn paste_text(gate: &dyn Gate, text: &str) -> anyhow::Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    gate.checkpoint().map_err(gate_err)?;
    let generation = clipboard::begin_paste(text)?;
    let mut ev = Vec::with_capacity(4);
    keys::chord_events(&[keys::VK_CONTROL, 0x56], &mut ev);
    let r = send(&ev);
    // The restore runs later on a background thread (the app reads the
    // clipboard when it processes Ctrl+V), guarded by "still equals text".
    clipboard::schedule_restore(generation);
    r?;
    gate.record_step();
    Ok(())
}

/// Press a chord like "ctrl+shift+esc", "win+r", "enter", "alt+f4", "f5",
/// "ctrl+a". `repeat` times. Modifiers down in order, key down/up, modifiers up
/// in reverse, one SendInput per repeat. EXTENDEDKEY only for genuinely
/// extended keys. Accepts aliases: ctrl/control, alt/option, shift, win/windows/
/// cmd/command/super, esc/escape, enter/return, backspace/back, del/delete,
/// ins/insert, pgup/pageup, pgdn/pagedown, home, end, up/down/left/right, tab,
/// space, capslock, printscreen, f1-f24, single characters, plus "plus" for '+'.
pub fn press_keys(gate: &dyn Gate, chord: &str, repeat: u32) -> anyhow::Result<()> {
    let vks = keys::parse(chord)?;
    let mut ev = Vec::with_capacity(vks.len() * 2);
    keys::chord_events(&vks, &mut ev);
    for _ in 0..repeat.max(1) {
        gate.checkpoint().map_err(gate_err)?;
        send(&ev)?;
        gate.record_step();
    }
    Ok(())
}

/// Parse a chord into virtual-key codes (modifiers first). Error lists the bad token.
pub fn parse_keys(chord: &str) -> anyhow::Result<Vec<u16>> {
    keys::parse(chord)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds() {
        let v = Rect::new(-1920, 0, 1920, 1080);
        assert!(check_point(Point::new(-1920, 0), v).is_ok());
        assert!(check_point(Point::new(1919, 1079), v).is_ok());
        let e = check_point(Point::new(1920, 5), v).unwrap_err().to_string();
        assert_eq!(e, "Coordinates (1920,5) are outside the desktop bounds x=-1920..1919, y=0..1079");
    }
    #[test]
    fn norm() {
        let v = Rect::new(0, 0, 1920, 1080);
        assert_eq!(normalize(Point::new(0, 0), v), (0, 0));
        assert_eq!(normalize(Point::new(1919, 1079), v), (65535, 65535));
        let v2 = Rect::new(-1920, 0, 1920, 1080);
        assert_eq!(normalize(Point::new(-1920, 0), v2).0, 0);
    }
    #[test]
    fn path() {
        let p = drag_path(Point::new(0, 0), Point::new(100, 50), 40);
        assert_eq!(p.len(), 5);
        assert_eq!(*p.last().unwrap(), Point::new(100, 50));
        assert!(p.windows(2).all(|w| w[1].x >= w[0].x));
        assert_eq!(drag_path(Point::new(0, 0), Point::new(9, 9), 0).len(), 1);
    }
    #[test]
    fn buttons() {
        assert_eq!(Button::parse(" Right ").unwrap(), Button::Right);
        assert!(Button::parse("x").is_err());
    }
}
