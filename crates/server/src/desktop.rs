//! Desktop tools: run serialised on the desktop worker under the control lease.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde_json::Value;
use wm_capture::{Annotation, Frame, HideSpec, ImageFormat};
use wm_core::win::{self, EnumOpts};
use wm_core::{Gate, NoGate, Point, Rect, Stopwatch, WindowInfo};
use wm_input::Button;
use wm_uia::{ElementAction, SnapshotOpts};

use crate::args::Args;
use crate::format;
use crate::services;
use crate::tools::{Out, ToolResult};

pub fn run(name: &str, a: &Args) -> ToolResult {
    let Some(ctl) = services::controller() else {
        return dispatch(name, a, &NoGate);
    };
    let token = ctl.begin_call(name)?;
    let gate: Arc<dyn Gate> = ctl.gate(&token);
    let r = dispatch(name, a, gate.as_ref());
    ctl.end_call(token);
    r
}

fn dispatch(name: &str, a: &Args, gate: &dyn Gate) -> ToolResult {
    match name {
        "Screenshot" => screenshot(a),
        "Snapshot" => snapshot(a),
        "Click" => click(a, gate).map(Out::text),
        "Type" => type_(a, gate).map(Out::text),
        "Scroll" => scroll(a, gate).map(Out::text),
        "Move" => move_(a, gate).map(Out::text),
        "Shortcut" => shortcut(a, gate).map(Out::text),
        "Actions" => actions(a, gate),
        "Element" => element(a).map(Out::text),
        "WaitFor" => wait_for(a),
        "App" => app(a, gate).map(Out::text),
        "Browser" => browser(a, gate).map(Out::text),
        "Terminal" => terminal(a, gate).map(Out::text),
        other => bail!("unknown desktop tool {other}"),
    }
}

// ------------------------------------------------------------------ helpers

fn pulse() {
    if let Some(c) = services::controller() {
        c.capture_pulse();
    }
}

pub fn hide_list(a: &Args) -> Vec<String> {
    match a.str_list(&["hide"]) {
        Some(v) => v.into_iter().filter(|s| !s.eq_ignore_ascii_case("none") && !s.trim().is_empty()).collect(),
        None => wm_core::util::env_str("WINMCP_HIDE")
            .unwrap_or_else(|| "claude".into())
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
            .collect(),
    }
}

fn max_image() -> (u32, u32) {
    let s = wm_core::util::env_str("WINMCP_MAX_IMAGE").unwrap_or_else(|| "1920x1080".into());
    let mut it = s.split(['x', 'X', '*', ',']);
    let w = it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(1920);
    let h = it.next().and_then(|v| v.trim().parse().ok()).unwrap_or(1080);
    (w, h)
}

/// Find one window by title/process/hwnd; error lists what is open.
pub fn find_window(q: &str) -> Result<WindowInfo> {
    let found = win::find_windows(q);
    if let Some(w) = found.into_iter().next() {
        return Ok(w);
    }
    let open: Vec<String> =
        win::enum_windows(EnumOpts::default()).into_iter().take(15).map(|w| format!("\"{}\"", w.title)).collect();
    bail!("No window matching \"{q}\". Open windows: {}", if open.is_empty() { "none".into() } else { open.join(", ") })
}

/// Capture rect from region / display params (None = whole virtual screen).
fn capture_rect(a: &Args) -> Result<(Rect, Vec<String>)> {
    let vs = win::virtual_screen();
    let mut lines = Vec::new();
    if let Some(r) = a.rect(&["region"])? {
        if !r.intersects(&vs) {
            bail!("region {} does not overlap the virtual screen bounds {}", r, vs);
        }
        lines.push(format!("Screenshot Region: {}", format::rect_str(&r)));
        lines.push("Coordinate Space: Virtual desktop coordinates".into());
        return Ok((r, lines));
    }
    if let Some(ds) = a.ints(&["display"])? {
        if !ds.is_empty() {
            let mons = win::monitors();
            if mons.is_empty() {
                bail!("No displays detected");
            }
            let avail: Vec<String> = mons.iter().map(|m| m.index.to_string()).collect();
            let mut r = Rect::default();
            let mut chosen = Vec::new();
            for d in ds {
                if d < 0 {
                    bail!("display must contain only zero-based active display indices");
                }
                let m = mons.iter().find(|m| m.index as i64 == d).ok_or_else(|| {
                    anyhow!("Invalid display index {d}. Available displays: {}", avail.join(","))
                })?;
                r = r.union(&m.rect);
                if !chosen.contains(&d) {
                    chosen.push(d);
                }
            }
            lines.push(format!(
                "Selected Displays: {}",
                chosen.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(",")
            ));
            if r != vs {
                lines.push(format!("Screenshot Region: {}", format::rect_str(&r)));
                lines.push("Coordinate Space: Virtual desktop coordinates".into());
            }
            return Ok((r, lines));
        }
    }
    Ok((vs, lines))
}

struct Image {
    b64: String,
    mime: &'static str,
    lines: Vec<String>,
}

/// Fit, annotate, encode. `boxes` are screen rects with ids.
fn finish_image(frame: Frame, a: &Args, boxes: Vec<(Rect, u32)>, cursor_mark: bool) -> Result<Image> {
    let (ow, oh) = (frame.width, frame.height);
    let origin = frame.origin;
    let scale = a.f64(&["scale"])?.unwrap_or(1.0).clamp(0.1, 1.0);
    let (mw, mh) = max_image();
    let sw = Stopwatch::start();
    let mut f = wm_capture::fit(frame, mw, mh, scale);
    let fit_ms = sw.ms();
    let k = ow as f64 / f.width.max(1) as f64;
    let grid = match a.ints(&["grid"])? {
        Some(v) if v.len() == 2 && v[0] > 0 && v[1] > 0 => Some((v[0] as u32, v[1] as u32)),
        _ => match (a.i64(&["width_reference_line"])?, a.i64(&["height_reference_line"])?) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some((w as u32, h as u32)),
            _ => None,
        },
    };
    if !boxes.is_empty() || cursor_mark || grid.is_some() {
        let ann = Annotation { boxes, cursor: cursor_mark.then(win::cursor_pos), grid };
        wm_capture::annotate(&mut f, &ann, 1.0 / k);
    }
    let fmt = match a.str_or(&["format"], "png").to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => ImageFormat::Jpeg(a.u32_or(&["quality"], 80)?.clamp(1, 100) as u8),
        _ => ImageFormat::Png,
    };
    let sw = Stopwatch::start();
    let bytes = wm_capture::encode(&f, fmt)?;
    let enc_ms = sw.ms();
    let mut lines = format::mapping_lines(ow, oh, f.width, f.height, origin, k);
    lines.push(format!(
        "Image: {} {} bytes (resize {}, encode {})",
        fmt.mime(),
        bytes.len(),
        wm_core::util::fmt_ms(fit_ms),
        wm_core::util::fmt_ms(enc_ms)
    ));
    Ok(Image { b64: base64::engine::general_purpose::STANDARD.encode(&bytes), mime: fmt.mime(), lines })
}

fn foreground_and_others() -> (Option<WindowInfo>, Vec<WindowInfo>) {
    let fg = win::foreground_window();
    let wins = win::enum_windows(EnumOpts::default());
    let focused = fg.and_then(|h| wins.iter().find(|w| w.hwnd == h).cloned()).or_else(|| {
        fg.filter(|h| win::is_window(*h)).map(|h| win::window_info(h, 0)).filter(|w| w.class != "Progman")
    });
    let others = wins.into_iter().filter(|w| Some(w.hwnd) != focused.as_ref().map(|f| f.hwnd)).collect();
    (focused, others)
}

// ------------------------------------------------------------------ Screenshot

fn screenshot(a: &Args) -> ToolResult {
    let cap = services::capturer();
    let hide = HideSpec { processes: hide_list(a), hwnds: vec![] };
    let mut lines = Vec::new();
    let sw = Stopwatch::start();
    let (frame, info) = if let Some(q) = a.str(&["window"]).filter(|s| !s.trim().is_empty()) {
        let w = find_window(&q)?;
        lines.push(format!("Window: \"{}\" ({}, handle {}) frame {}", w.title, w.process, w.hwnd, w.frame));
        cap.capture_window(w.hwnd).with_context(|| format!("capturing window \"{}\"", w.title))?
    } else {
        let (rect, extra) = capture_rect(a)?;
        lines.extend(extra);
        cap.capture(rect, &hide)?
    };
    let cap_ms = sw.ms();
    pulse();
    let backend = frame.backend.clone();
    let annotate = a.bool(&["annotate", "use_annotation"], false)? || a.get(&["grid"]).is_some();
    let img = finish_image(frame, a, vec![], annotate)?;
    let mut text = vec![format::cursor_line(Some(win::cursor_pos()))];
    text.extend(img.lines);
    text.push(format::displays_line(&win::monitors()));
    text.extend(lines);
    if !info.hidden.is_empty() {
        let rs: Vec<String> = info.hidden.iter().map(format::rect_str).collect();
        text.push(format!("Hidden (silently removed): {} at {}", hide.processes.join(","), rs.join(" ")));
    }
    text.push(format!(
        "Screenshot Backend: {backend} (capture {}, compose {}, total {})",
        wm_core::util::fmt_ms(info.capture_ms),
        wm_core::util::fmt_ms(info.compose_ms),
        wm_core::util::fmt_ms(cap_ms)
    ));
    let (focused, others) = foreground_and_others();
    text.push(String::new());
    text.push(format::windows_section(focused.as_ref(), &others));
    Ok(Out { text, images: vec![(img.b64, img.mime)], is_error: false })
}

// ------------------------------------------------------------------ Snapshot

/// Default UIA targets when the foreground window belongs to a hidden process
/// (usually Claude itself): the topmost other app window plus visible non-app
/// top-level windows (taskbar, popups, menus).
fn default_targets_skipping(hidden: &[String]) -> Vec<isize> {
    let all = win::enum_windows(EnumOpts { include_untitled: true, include_non_app: true, include_minimized: false, skip_own: true });
    let is_hidden = |w: &WindowInfo| hidden.iter().any(|p| p.trim_end_matches(".exe").eq_ignore_ascii_case(&w.process));
    let mut out = Vec::new();
    if let Some(app) = all.iter().find(|w| w.is_app && !is_hidden(w) && !w.title.is_empty()) {
        out.push(app.hwnd);
    }
    for w in &all {
        if w.is_app || is_hidden(w) || matches!(w.class.as_str(), "Progman" | "WorkerW") {
            continue;
        }
        if w.frame.area() < 16 {
            continue;
        }
        out.push(w.hwnd);
    }
    out
}

fn snapshot(a: &Args) -> ToolResult {
    let uia = services::uia()?;
    let hidden = hide_list(a);
    let mut windows: Vec<isize> = Vec::new();
    if let Some(list) = a.str_list(&["window", "windows"]) {
        for q in list.iter().filter(|q| !q.trim().is_empty()) {
            windows.push(find_window(q)?.hwnd);
        }
    }
    if windows.is_empty() {
        if let Some(fg) = win::foreground_window() {
            let p = win::process_name(win::window_pid(fg));
            if hidden.iter().any(|h| h.trim_end_matches(".exe").eq_ignore_ascii_case(&p)) {
                windows = default_targets_skipping(&hidden);
            }
        }
    }
    let use_dom = a.bool(&["use_dom"], false)?;
    let use_vision = a.bool(&["use_vision"], false)?;
    let (cap_rect, region_lines) = capture_rect(a)?;
    let region = if a.get(&["region", "display"]).is_some() { Some(cap_rect) } else { None };
    let max_elements = a.u32_or(&["max_elements"], wm_core::util::env_u64("WINMCP_MAX_ELEMENTS", 500) as u32)? as usize;
    let snap = uia
        .snapshot(SnapshotOpts { windows, dom: use_dom, region, max_elements: max_elements.max(1), words: false })
        .context("Error capturing desktop state")?;

    let mut text = vec![format::cursor_line(Some(win::cursor_pos()))];
    let mut images = Vec::new();
    if use_vision {
        let hide = HideSpec { processes: hidden.clone(), hwnds: vec![] };
        let (frame, _info) = services::capturer().capture(cap_rect, &hide)?;
        pulse();
        let boxes = if a.bool(&["annotate", "use_annotation"], true)? {
            snap.elements.iter().filter(|e| !e.scrollable).map(|e| (e.rect, e.id)).collect()
        } else {
            vec![]
        };
        let annotate = !boxes.is_empty();
        let img = finish_image(frame, a, boxes, annotate)?;
        text.extend(img.lines);
        images.push((img.b64, img.mime));
    }
    text.push(format::displays_line(&win::monitors()));
    text.extend(region_lines);
    text.push(format!("UI Tree: {} elements in {}", snap.elements.len(), wm_core::util::fmt_ms(snap.elapsed_ms)));
    if !snap.failed_windows.is_empty() {
        text.push(format!("Skipped (not responding): {}", snap.failed_windows.join(", ")));
    }
    let (focused, others) = foreground_and_others();
    text.push(String::new());
    text.push(format::windows_section(focused.as_ref(), &others));
    text.push(String::new());
    text.push("UI Tree:".into());
    text.push(if snap.text.trim().is_empty() { "No elements found.".into() } else { snap.text.clone() });
    Ok(Out { text, images, is_error: false })
}

// ------------------------------------------------------------------ input

/// Target from id/label (latest Snapshot) or loc. Returns point and a label for messages.
fn target(a: &Args) -> Result<Option<(Point, String)>> {
    if let Some(id) = a.i64(&["id", "label"])? {
        let uia = services::uia()?;
        let e = uia.element(id as u32).map_err(|e| anyhow!("Failed to find element with id {id}: {e}"))?;
        return Ok(Some((e.center, format!(" on {} \"{}\" [#{}]", e.control_type, e.name, e.id))));
    }
    Ok(a.point(&["loc"])?.map(|p| (p, String::new())))
}

fn click(a: &Args, gate: &dyn Gate) -> Result<String> {
    let (p, what) = target(a)?.ok_or_else(|| anyhow!("Either loc or id must be provided."))?;
    wm_input::validate_point(p)?;
    let button = Button::parse(&a.str_or(&["button"], "left"))?;
    let clicks = a.u32_or(&["clicks"], 1)?;
    let mods = a.str_list(&["modifiers"]).unwrap_or_default();
    wm_input::click(gate, p, button, clicks, &mods)?;
    let kind = match clicks {
        0 => "Hovered",
        1 => "Single",
        2 => "Double",
        3 => "Triple",
        _ => "Multi",
    };
    let btn = format!("{button:?}").to_ascii_lowercase();
    let mods_s = if mods.is_empty() { String::new() } else { format!(" with {}", mods.join("+")) };
    Ok(if clicks == 0 {
        format!("Hovered at ({},{}){what}.", p.x, p.y)
    } else {
        format!("{kind} {btn} clicked at ({},{}){what}{mods_s}.", p.x, p.y)
    })
}

fn type_(a: &Args, gate: &dyn Gate) -> Result<String> {
    let text = a.req_str(&["text"])?;
    let tgt = target(a)?;
    let mut where_ = " into the focused element".to_string();
    if let Some((p, what)) = &tgt {
        wm_input::validate_point(*p)?;
        wm_input::click(gate, *p, Button::Left, 1, &[])?;
        std::thread::sleep(Duration::from_millis(wm_input::settle_ms()));
        where_ = format!(" at ({},{}){what}", p.x, p.y);
    }
    match a.str_or(&["caret_position"], "idle").as_str() {
        "start" => wm_input::press_keys(gate, "ctrl+home", 1)?,
        "end" => wm_input::press_keys(gate, "ctrl+end", 1)?,
        _ => {}
    }
    if a.bool(&["clear"], false)? {
        wm_input::press_keys(gate, "ctrl+a", 1)?;
        wm_input::press_keys(gate, "backspace", 1)?;
    }
    let paste = a.bool(&["paste"], false)? || text.chars().count() > 4000;
    if !text.is_empty() {
        if paste {
            wm_input::paste_text(gate, &text)?;
        } else {
            wm_input::type_text(gate, &text)?;
        }
    }
    if a.bool(&["press_enter"], false)? {
        wm_input::press_keys(gate, "enter", 1)?;
    }
    let preview = wm_core::text::one_line(&text, 80);
    Ok(format!("Typed \"{preview}\" ({} chars{}){where_}.", text.chars().count(), if paste { ", pasted" } else { "" }))
}

fn scroll(a: &Args, gate: &dyn Gate) -> Result<String> {
    let tgt = target(a)?;
    let dir = a.str_or(&["direction"], "down").to_ascii_lowercase();
    // Python compat: type=horizontal with up/down -> left/right.
    let dir = match (a.str_or(&["type"], "vertical").as_str(), dir.as_str()) {
        ("horizontal", "up") => "left".to_string(),
        ("horizontal", "down") => "right".to_string(),
        _ => dir,
    };
    let n = a.u32_or(&["amount", "wheel_times"], 3)?.max(1);
    if let Some((p, _)) = &tgt {
        wm_input::validate_point(*p)?;
    }
    wm_input::scroll(gate, tgt.as_ref().map(|t| t.0), &dir, n)?;
    let at = match &tgt {
        Some((p, what)) => format!(" at ({},{}){what}", p.x, p.y),
        None => {
            let c = win::cursor_pos();
            format!(" at the cursor ({},{})", c.x, c.y)
        }
    };
    Ok(format!("Scrolled {dir} by {n} notch{}{at}.", if n == 1 { "" } else { "es" }))
}

fn move_(a: &Args, gate: &dyn Gate) -> Result<String> {
    let (p, what) = target(a)?.ok_or_else(|| anyhow!("Either loc or id must be provided."))?;
    wm_input::validate_point(p)?;
    let drag = a.bool(&["drag"], false)?;
    let from = a.point(&["from_loc"])?;
    let dur = a.f64(&["duration"])?;
    if !drag && (from.is_some() || dur.is_some()) {
        bail!("from_loc and duration require drag=True");
    }
    if drag {
        let start = from.unwrap_or_else(win::cursor_pos);
        wm_input::validate_point(start)?;
        let dur_ms = match dur {
            Some(d) if !(0.0..=10.0).contains(&d) => bail!("duration must be between 0 and 10 seconds"),
            Some(d) => Some((d * 1000.0).round() as u64),
            None => None,
        };
        wm_input::drag(gate, start, p, dur_ms)?;
        Ok(format!(
            "Dragged from ({},{}) to ({},{}){what}{}.",
            start.x,
            start.y,
            p.x,
            p.y,
            dur.map(|d| format!(" over {d:.3} seconds")).unwrap_or_default()
        ))
    } else {
        wm_input::move_to(gate, p)?;
        Ok(format!("Moved the mouse pointer to ({},{}){what}.", p.x, p.y))
    }
}

fn shortcut(a: &Args, gate: &dyn Gate) -> Result<String> {
    let keys = a.req_str(&["keys", "shortcut", "key"])?;
    let repeat = a.u32_or(&["repeat"], 1)?.clamp(1, 100);
    wm_input::press_keys(gate, &keys, repeat)?;
    Ok(if repeat > 1 { format!("Pressed {keys} ×{repeat}.") } else { format!("Pressed {keys}.") })
}

// ------------------------------------------------------------------ Actions

fn actions(a: &Args, gate: &dyn Gate) -> ToolResult {
    let steps = a.array(&["steps", "actions"])?.ok_or_else(|| anyhow!("steps is required"))?;
    if steps.is_empty() {
        bail!("steps must contain at least one step");
    }
    let stop = a.bool(&["stop_on_error"], true)?;
    let mut lines = Vec::new();
    let mut failed = false;
    for (i, step) in steps.iter().enumerate() {
        let Value::Object(m) = step else {
            lines.push(format!("{}. invalid step (not an object)", i + 1));
            failed = true;
            if stop {
                break;
            }
            continue;
        };
        let sa = Args(m);
        let kind = sa.str_or(&["do", "action", "type_", "kind"], "").to_ascii_lowercase();
        let sw = Stopwatch::start();
        let r: Result<String> = match kind.as_str() {
            "click" | "left_click" => click(&sa, gate),
            "double_click" | "doubleclick" => {
                let mut m2 = m.clone();
                m2.insert("clicks".into(), 2.into());
                click(&Args(&m2), gate)
            }
            "right_click" | "rightclick" => {
                let mut m2 = m.clone();
                m2.insert("button".into(), "right".into());
                click(&Args(&m2), gate)
            }
            "hover" | "move" => move_(&sa, gate),
            "type" | "write" => type_(&sa, gate),
            "key" | "keys" | "shortcut" | "press" => shortcut(&sa, gate),
            "scroll" => scroll(&sa, gate),
            "drag" => {
                let mut m2 = m.clone();
                m2.insert("drag".into(), true.into());
                if let Some(to) = m.get("to") {
                    m2.insert("loc".into(), to.clone());
                }
                move_(&Args(&m2), gate)
            }
            "wait" | "sleep" => {
                let ms = sa.f64(&["ms"])?.or(sa.f64(&["seconds"])?.map(|s| s * 1000.0)).unwrap_or(200.0);
                let ms = ms.clamp(0.0, 30_000.0);
                gate.checkpoint()?;
                std::thread::sleep(Duration::from_millis(ms as u64));
                Ok(format!("Waited {ms:.0} ms."))
            }
            "element" => element(&sa),
            "" => Err(anyhow!("step needs \"do\" (click, type, key, scroll, drag, wait, element, ...)")),
            o => Err(anyhow!("unknown step kind \"{o}\"")),
        };
        let t = wm_core::util::fmt_ms(sw.ms());
        match r {
            Ok(msg) => lines.push(format!("{}. {msg} ({t})", i + 1)),
            Err(e) => {
                failed = true;
                let gate_err = e.downcast_ref::<wm_core::GateError>().is_some();
                let msg = match e.downcast_ref::<wm_core::GateError>() {
                    Some(g) => g.json.clone(),
                    None => format!("{e:#}"),
                };
                lines.push(format!("{}. FAILED: {msg}", i + 1));
                if stop || gate_err {
                    if i + 1 < steps.len() {
                        lines.push(format!("Stopped; {} step(s) not run.", steps.len() - i - 1));
                    }
                    break;
                }
            }
        }
    }
    let mut out = Out { text: lines, images: vec![], is_error: failed };
    if a.bool(&["screenshot"], false)? && !failed {
        std::thread::sleep(Duration::from_millis(wm_core::util::env_u64("WINMCP_ACTIONS_SHOT_DELAY_MS", 120)));
        let empty = serde_json::Map::new();
        let shot = screenshot(&Args(&empty))?;
        out.text.push(String::new());
        out.text.extend(shot.text);
        out.images.extend(shot.images);
    }
    Ok(out)
}

// ------------------------------------------------------------------ Element

fn element(a: &Args) -> Result<String> {
    let id = a.i64(&["id", "label"])?.ok_or_else(|| anyhow!("id is required"))? as u32;
    let action = a.str_or(&["action", "op"], "get").to_ascii_lowercase();
    let act = match action.as_str() {
        "get" | "details" | "info" => ElementAction::Get,
        "invoke" | "click" | "press" => ElementAction::Invoke,
        "toggle" => ElementAction::Toggle,
        "expand" => ElementAction::Expand,
        "collapse" => ElementAction::Collapse,
        "select" => ElementAction::Select { add: false },
        "add_to_selection" => ElementAction::Select { add: true },
        "set_value" | "value" | "fill" => {
            ElementAction::SetValue(a.str(&["value", "text"]).ok_or_else(|| anyhow!("value is required for set_value"))?)
        }
        "set_range" | "slide" => ElementAction::SetRange(
            a.f64(&["value"])?.ok_or_else(|| anyhow!("value (number) is required for set_range"))?,
        ),
        "focus" => ElementAction::Focus,
        "scroll_into_view" | "show" => ElementAction::ScrollIntoView,
        o => bail!("unknown element action \"{o}\""),
    };
    services::uia()?.act(id, act)
}

// ------------------------------------------------------------------ WaitFor

fn contains_ci(hay: &str, needle: &str) -> bool {
    hay.to_lowercase().contains(&needle.to_lowercase())
}

fn wait_for(a: &Args) -> ToolResult {
    let cond = a.req_str(&["condition"])?.trim().to_lowercase().replace('-', "_");
    let cond = match cond.as_str() {
        "text" => "text_exists",
        "window" | "active" => "active_window",
        "element" | "element_enabled" => "element_exists",
        "focused" => "focused_element",
        "closed" => "window_closed",
        "exists" => "window_exists",
        c => c,
    }
    .to_string();
    let text = a.str(&["text"]).filter(|s| !s.is_empty());
    let window = a.str(&["window", "window_name"]).filter(|s| !s.is_empty());
    let timeout = a.f64(&["timeout"])?.unwrap_or(10.0);
    if !(timeout > 0.0 && timeout <= 120.0) {
        bail!("timeout must be greater than 0 and at most 120 seconds");
    }
    let interval = a.f64(&["interval"])?.unwrap_or(0.1);
    if !(interval > 0.0 && interval <= 5.0) {
        bail!("interval must be greater than 0 and at most 5 seconds");
    }
    let need = |v: &Option<String>, what: &str| v.clone().ok_or_else(|| anyhow!("{what} is required for {cond}"));
    let sw = Stopwatch::start();
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        let (ok, detail): (bool, String) = match cond.as_str() {
            "active_window" => {
                let q = window.clone().or(text.clone()).ok_or_else(|| anyhow!("text or window is required"))?;
                let t = win::foreground_window().map(win::window_title).unwrap_or_default();
                (contains_ci(&t, &q) || wm_core::fuzzy::score(&q, &t) >= 85, format!("active window \"{t}\""))
            }
            "window_exists" | "window_closed" => {
                let q = window.clone().or(text.clone()).ok_or_else(|| anyhow!("text or window is required"))?;
                let found = win::enum_windows(EnumOpts::default())
                    .into_iter()
                    .find(|w| contains_ci(&w.title, &q) || contains_ci(&w.process, &q));
                let exists = found.is_some();
                let d = found.map(|w| format!("window \"{}\" exists", w.title)).unwrap_or_else(|| "no matching window".into());
                (if cond == "window_exists" { exists } else { !exists }, d)
            }
            "element_exists" | "text_exists" => {
                let t = need(&text, "text")?;
                let hwnd = match &window {
                    Some(w) => Some(find_window(w)?.hwnd),
                    None => None,
                };
                if cond == "text_exists"
                    && window.is_none()
                    && let Some(w) = win::enum_windows(EnumOpts::default()).into_iter().find(|w| contains_ci(&w.title, &t))
                {
                    (true, format!("window title \"{}\"", w.title))
                } else {
                    let found = services::uia()?.find(hwnd, &t, 1)?;
                    match found.first() {
                        Some(e) => (true, format!("{} \"{}\" at ({},{})", e.control_type, e.name, e.center.x, e.center.y)),
                        None => (false, format!("'{t}' not found")),
                    }
                }
            }
            "focused_element" => {
                let t = need(&text, "text")?;
                match services::uia()?.focused()? {
                    Some(e) => {
                        let hit = contains_ci(&e.name, &t) || e.value.as_deref().is_some_and(|v| contains_ci(v, &t));
                        (hit, format!("focused {} \"{}\"", e.control_type, e.name))
                    }
                    None => (false, "no focused element".into()),
                }
            }
            _ => bail!(
                "condition must be one of: active_window, window_exists, window_closed, element_exists, focused_element, text_exists"
            ),
        };
        let el = sw.ms() / 1000.0;
        if ok {
            return Ok(Out::text(format!(
                "WaitFor condition '{cond}' satisfied after {el:.2}s and {attempts} attempt(s): {detail}."
            )));
        }
        if el >= timeout {
            bail!("Timed out after {timeout:.2}s waiting for '{cond}': {detail}.");
        }
        let rem = timeout - el;
        std::thread::sleep(Duration::from_secs_f64(interval.min(rem)));
    }
}

// ------------------------------------------------------------------ App

fn app(a: &Args, gate: &dyn Gate) -> Result<String> {
    let action = a.str_or(&["action", "mode"], "launch").to_ascii_lowercase();
    let name = a.str(&["name"]).filter(|s| !s.trim().is_empty());
    let win_or_fg = || -> Result<WindowInfo> {
        match &name {
            Some(n) => find_window(n),
            None => {
                let h = win::foreground_window().ok_or_else(|| anyhow!("No active window found"))?;
                Ok(win::window_info(h, 0))
            }
        }
    };
    let _ = gate;
    match action.as_str() {
        "launch" | "launch_executable" | "open" | "start" => {
            let path = a.str(&["path", "executable"]).filter(|s| !s.trim().is_empty());
            if name.is_none() && path.is_none() {
                bail!("name (Start-menu app) or path (executable) is required for launch");
            }
            let args: Vec<String> = a.str_list(&["args"]).unwrap_or_default();
            let cwd = a.str(&["cwd"]);
            let wait = a.u32_or(&["wait_ms"], 8000)? as u64;
            let (msg, _w) = wm_sys::apps::launch(name.as_deref(), path.as_deref(), &args, cwd.as_deref(), wait)?;
            Ok(msg)
        }
        "switch" | "focus" | "activate" => wm_sys::apps::switch_to(win_or_fg()?.hwnd),
        "resize" | "move" => {
            let w = win_or_fg()?;
            let loc = a.point(&["loc", "window_loc"])?;
            let size = a.point(&["size", "window_size"])?;
            if loc.is_none() && size.is_none() {
                bail!("loc=[x,y] and/or size=[w,h] is required for {action}");
            }
            let cur = w.rect;
            let (x, y) = loc.map(|p| (p.x, p.y)).unwrap_or((cur.left, cur.top));
            let (ww, hh) = size.map(|p| (p.x, p.y)).unwrap_or((cur.width(), cur.height()));
            if ww <= 0 || hh <= 0 {
                bail!("size must be positive");
            }
            wm_sys::apps::set_rect(w.hwnd, Rect::from_xywh(x, y, ww, hh))
        }
        "minimize" | "maximize" | "restore" | "close" => wm_sys::apps::show(win_or_fg()?.hwnd, &action),
        "dock" => {
            let w = win_or_fg()?;
            let side = a.str_or(&["side"], "right");
            let width = match a.i64(&["width"])? {
                Some(v) => v as i32,
                None if w.process == "claude" => 768,
                None => win::monitor_for_window(w.hwnd).map(|m| m.work.width() / 2).unwrap_or(960),
            };
            wm_sys::apps::dock(w.hwnd, &side, width)
        }
        "list" => {
            let mut s = String::new();
            let (focused, others) = foreground_and_others();
            s.push_str(&format::windows_section(focused.as_ref(), &others));
            if a.bool(&["apps"], false)? {
                let apps = wm_sys::apps::list_apps()?;
                s.push_str(&format!("\n\nStart-menu apps ({}):\n", apps.len()));
                let names: Vec<String> = apps.iter().map(|e| e.name.clone()).collect();
                s.push_str(&names.join("; "));
            }
            Ok(s)
        }
        o => bail!("unknown App action \"{o}\" (launch, switch, resize, move, minimize, maximize, restore, close, dock, list)"),
    }
}

// ------------------------------------------------------------------ Browser

fn browser_window(a: &Args) -> Result<WindowInfo> {
    if let Some(q) = a.str(&["window"]).filter(|s| !s.trim().is_empty()) {
        return find_window(&q);
    }
    if let Some(fg) = win::foreground_window() {
        let w = win::window_info(fg, 0);
        if w.is_browser {
            return Ok(w);
        }
    }
    win::enum_windows(EnumOpts::default())
        .into_iter()
        .find(|w| w.is_browser && w.state != wm_core::WinState::Minimized)
        .or_else(|| win::enum_windows(EnumOpts::default()).into_iter().find(|w| w.is_browser))
        .ok_or_else(|| anyhow!("No browser window found. Use Browser action=open with a url first."))
}

fn browser_exe(b: &str) -> Option<&'static str> {
    match b.to_ascii_lowercase().as_str() {
        "chrome" | "google chrome" => Some("chrome.exe"),
        "edge" | "msedge" | "microsoft edge" => Some("msedge.exe"),
        "firefox" => Some("firefox.exe"),
        _ => None,
    }
}

fn wait_new_browser_window(before: &[isize], timeout_ms: u64) -> Option<WindowInfo> {
    let sw = Stopwatch::start();
    while sw.ms() < timeout_ms as f64 {
        if let Some(w) = win::enum_windows(EnumOpts::default())
            .into_iter()
            .find(|w| w.is_browser && !before.contains(&w.hwnd))
        {
            return Some(w);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    None
}

fn focus(hwnd: isize) -> Result<()> {
    if win::foreground_window() != Some(hwnd) {
        wm_sys::apps::switch_to(hwnd)?;
    }
    Ok(())
}

fn browser(a: &Args, gate: &dyn Gate) -> Result<String> {
    let action = a.req_str(&["action"])?.to_ascii_lowercase();
    let url = a.str(&["url"]).filter(|s| !s.trim().is_empty());
    match action.as_str() {
        "open" => {
            let url = url.ok_or_else(|| anyhow!("url is required for open"))?;
            let before: Vec<isize> = win::enum_windows(EnumOpts::default()).iter().map(|w| w.hwnd).collect();
            let b = a.str_or(&["browser"], "default");
            match browser_exe(&b) {
                Some(exe) => crate::system::shell_open(exe, Some(&format!("--new-window \"{url}\"")))?,
                None => crate::system::shell_open(&url, None)?,
            }
            let sw = Stopwatch::start();
            match wait_new_browser_window(&before, 6000) {
                Some(w) => Ok(format!(
                    "Opened {url} in a new {} window (\"{}\", handle {}) in {}.",
                    w.process,
                    w.title,
                    w.hwnd,
                    wm_core::util::fmt_ms(sw.ms())
                )),
                None => Ok(format!("Opened {url} (it may have opened as a tab in an existing browser window).")),
            }
        }
        "navigate" | "goto" | "new_tab" => {
            let w = browser_window(a)?;
            focus(w.hwnd)?;
            if action == "new_tab" {
                wm_input::press_keys(gate, "ctrl+t", 1)?;
                if url.is_none() {
                    return Ok(format!("Opened a new tab in \"{}\".", w.title));
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            let url = url.ok_or_else(|| anyhow!("url is required for navigate"))?;
            wm_input::press_keys(gate, "ctrl+l", 1)?;
            std::thread::sleep(Duration::from_millis(25));
            wm_input::type_text(gate, &url)?;
            wm_input::press_keys(gate, "enter", 1)?;
            Ok(format!("Navigating to {url} in {} (\"{}\").", w.process, w.title))
        }
        "back" | "forward" | "reload" | "refresh" | "close_tab" => {
            let w = browser_window(a)?;
            focus(w.hwnd)?;
            let keys = match action.as_str() {
                "back" => "alt+left",
                "forward" => "alt+right",
                "close_tab" => "ctrl+w",
                _ => "f5",
            };
            wm_input::press_keys(gate, keys, 1)?;
            Ok(format!("{action} in \"{}\" ({keys}).", w.title))
        }
        "tabs" => {
            let w = browser_window(a)?;
            let tabs = services::uia()?.browser_tabs(w.hwnd)?;
            if tabs.is_empty() {
                return Ok(format!("No tabs found in \"{}\".", w.title));
            }
            let mut s = format!("Tabs in \"{}\" ({}):", w.title, w.process);
            for t in tabs {
                s.push_str(&format!("\n{}{} {}", t.index, if t.selected { "*" } else { " " }, t.title));
            }
            Ok(s)
        }
        "switch_tab" => {
            let w = browser_window(a)?;
            let idx = a.i64(&["index"])?.ok_or_else(|| anyhow!("index is required for switch_tab"))?;
            services::uia()?.select_tab(w.hwnd, idx.max(0) as usize)
        }
        "url" => {
            let w = browser_window(a)?;
            Ok(match services::uia()?.browser_url(w.hwnd)? {
                Some(u) => format!("{u}  (\"{}\")", w.title),
                None => format!("Address bar not found in \"{}\".", w.title),
            })
        }
        "read" | "text" => {
            let w = browser_window(a)?;
            let max = a.u32_or(&["max_chars"], 20000)? as usize;
            let t = services::uia()?.page_text(w.hwnd, max)?;
            Ok(format!("Page \"{}\":\n{t}", w.title))
        }
        o => bail!("unknown Browser action \"{o}\""),
    }
}

// ------------------------------------------------------------------ Terminal (visible windows)

const TERMINALS: &[&str] = &[
    "windowsterminal",
    "wt",
    "openconsole",
    "conhost",
    "powershell",
    "pwsh",
    "cmd",
    "alacritty",
    "wezterm-gui",
    "mintty",
    "tabby",
    "hyper",
];

fn terminal_window(a: &Args) -> Result<WindowInfo> {
    if let Some(q) = a.str(&["window"]).filter(|s| !s.trim().is_empty()) {
        return find_window(&q);
    }
    let is_term = |w: &WindowInfo| TERMINALS.contains(&w.process.as_str()) || w.class == "ConsoleWindowClass" || w.class == "CASCADIA_HOSTING_WINDOW_CLASS";
    if let Some(fg) = win::foreground_window() {
        let w = win::window_info(fg, 0);
        if is_term(&w) {
            return Ok(w);
        }
    }
    win::enum_windows(EnumOpts::default())
        .into_iter()
        .find(|w| is_term(w))
        .ok_or_else(|| anyhow!("No terminal window found (Windows Terminal, PowerShell, cmd). Use Terminal action=run for a hidden session, or App launch name=\"Terminal\"."))
}

fn terminal(a: &Args, gate: &dyn Gate) -> Result<String> {
    let action = a.str_or(&["action"], "screen").to_ascii_lowercase();
    let w = terminal_window(a)?;
    let max = a.u32_or(&["max_chars"], 6000)? as usize;
    match action.as_str() {
        "send" => {
            let text = a.str(&["text", "command"]).ok_or_else(|| anyhow!("text is required for send"))?;
            focus(w.hwnd)?;
            std::thread::sleep(Duration::from_millis(20));
            if text.chars().count() > 300 {
                wm_input::paste_text(gate, &text)?;
            } else {
                wm_input::type_text(gate, &text.replace('\n', "\r"))?;
            }
            if a.bool(&["enter"], true)? {
                wm_input::press_keys(gate, "enter", 1)?;
            }
            let wait = a.u32_or(&["wait_ms"], 400)?.min(30_000);
            std::thread::sleep(Duration::from_millis(wait as u64));
            let screen = services::uia()?.window_text(w.hwnd, max, true)?;
            Ok(format!("Sent to \"{}\" ({}). Screen (last {} chars):\n{screen}", w.title, w.process, max))
        }
        _ => {
            let screen = services::uia()?.window_text(w.hwnd, max, true)?;
            Ok(format!("Screen of \"{}\" ({}):\n{screen}", w.title, w.process))
        }
    }
}
