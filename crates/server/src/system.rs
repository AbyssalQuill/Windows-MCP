//! System tools: no lease, run concurrently.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::json;
use wm_core::text::wide;
use wm_core::win;

use crate::args::Args;
use crate::services;
use crate::tools::{Out, ToolResult};

pub fn run(name: &str, a: &Args) -> ToolResult {
    match name {
        "Control" => control(a),
        "Wait" => {
            let s = a.f64(&["seconds", "duration"])?.unwrap_or(1.0);
            if !(0.0..=600.0).contains(&s) {
                bail!("seconds must be between 0 and 600");
            }
            std::thread::sleep(Duration::from_secs_f64(s));
            Ok(Out::text(format!("Waited for {s} seconds.")))
        }
        "Terminal" => terminal(a).map(Out::text),
        "PowerShell" => powershell(a).map(Out::text),
        "FileSystem" => {
            let mode = a.req_str(&["mode"])?;
            let path = a.req_str(&["path"])?;
            let off = a.i64(&["offset"])?.map(|v| v.max(0) as usize);
            let lim = a.i64(&["limit"])?.map(|v| v.max(0) as usize);
            Ok(Out::text(wm_sys::fs::run(
                &mode,
                &path,
                a.str(&["destination"]).as_deref(),
                a.str(&["content"]).as_deref(),
                a.str(&["pattern"]).as_deref(),
                a.bool(&["recursive"], false)?,
                a.bool(&["append"], false)?,
                a.bool(&["overwrite"], false)?,
                off,
                lim,
            )))
        }
        "Clipboard" => {
            let mode = a.str_or(&["mode", "action"], "get").to_ascii_lowercase();
            match mode.as_str() {
                "get" => Ok(Out::text(match wm_input::clipboard::get_text()? {
                    Some(t) => format!("Clipboard content:\n{t}"),
                    None => "Clipboard is empty or contains non-text data.".into(),
                })),
                "set" => {
                    let t = a.str(&["text"]).ok_or_else(|| anyhow!("Error: text parameter required for set mode."))?;
                    wm_input::clipboard::set_text(&t)?;
                    let preview: String = t.chars().take(100).collect();
                    Ok(Out::text(format!(
                        "Clipboard set to: {preview}{}",
                        if t.chars().count() > 100 { "..." } else { "" }
                    )))
                }
                o => bail!("mode must be get or set (got {o})"),
            }
        }
        "Process" => {
            let mode = a.str_or(&["mode"], "list").to_ascii_lowercase();
            match mode.as_str() {
                "list" => Ok(Out::text(wm_sys::process::list(
                    a.str(&["name"]).as_deref(),
                    &a.str_or(&["sort_by"], "memory"),
                    a.u32_or(&["limit"], 20)? as usize,
                )?)),
                "kill" => Ok(Out::text(wm_sys::process::kill(
                    a.i64(&["pid"])?.map(|p| p as u32),
                    a.str(&["name"]).as_deref(),
                    a.bool(&["force"], false)?,
                )?)),
                o => bail!("mode must be list or kill (got {o})"),
            }
        }
        "Registry" => Ok(Out::text(wm_sys::registry::run(
            &a.req_str(&["mode"])?,
            &a.req_str(&["path"])?,
            a.str(&["name"]).as_deref(),
            a.str(&["value"]).as_deref(),
            &a.str_or(&["type", "kind"], "String"),
        )?)),
        other => bail!("unknown system tool {other}"),
    }
}

fn control(a: &Args) -> ToolResult {
    let action = a.str_or(&["action"], "status").to_ascii_lowercase();
    let ctl = services::controller();
    match action.as_str() {
        "status" => {
            let st = ctl.map(|c| c.status());
            let mons = win::monitors();
            let displays: Vec<_> = mons
                .iter()
                .map(|m| {
                    json!({
                        "index": m.index, "device": m.device, "primary": m.primary,
                        "bounds": {"left": m.rect.left, "top": m.rect.top, "right": m.rect.right, "bottom": m.rect.bottom, "width": m.rect.width(), "height": m.rect.height()},
                        "work_area": {"left": m.work.left, "top": m.work.top, "right": m.work.right, "bottom": m.work.bottom, "width": m.work.width(), "height": m.work.height()},
                        "resolution": format!("{}x{}", m.rect.width(), m.rect.height()),
                        "orientation": if m.rect.width() >= m.rect.height() { "landscape" } else { "portrait" },
                        "effective_dpi": m.dpi, "scale": m.scale,
                    })
                })
                .collect();
            let fg = win::foreground_window().map(|h| {
                let w = win::window_info(h, 0);
                json!({"title": w.title, "process": w.process, "handle": w.hwnd, "state": w.state.as_str()})
            });
            let c = win::cursor_pos();
            let v = json!({
                "state": st.as_ref().map(|s| s.state.clone()).unwrap_or_else(|| "disabled".into()),
                "generation": st.as_ref().map(|s| s.generation).unwrap_or(0),
                "wait_seconds": st.as_ref().map(|s| s.wait_seconds).unwrap_or(0.0),
                "overlay_excluded_from_capture": ctl.map(|c| c.affinity_ok()),
                "cursor": [c.x, c.y],
                "cursor_speed": wm_control::render::cursor_speed().name(),
                "system_cursor_hidden": wm_control::syscursor::hidden(),
                "foreground": fg,
                "displays": displays,
                "version": crate::VERSION,
            });
            Ok(Out::text(serde_json::to_string_pretty(&v)?))
        }
        "release" => {
            if let Some(c) = ctl {
                c.release();
            }
            Ok(Out::text("Released desktop control; the border fades out and the user's input is restored."))
        }
        "dock" | "undock" => {
            let w = match a.str(&["window"]).filter(|s| !s.trim().is_empty()) {
                Some(q) => crate::desktop::find_window(&q)?,
                None => win::claude_windows().into_iter().next().ok_or_else(|| anyhow!("Claude window not found"))?,
            };
            if action == "undock" {
                return Ok(Out::text(wm_sys::apps::show(w.hwnd, "maximize")?));
            }
            let side = a.str_or(&["side"], "right");
            let width = a.i64(&["width"])?.map(|v| v as i32).unwrap_or(768);
            Ok(Out::text(wm_sys::apps::dock(w.hwnd, &side, width)?))
        }
        "cursor_speed" => {
            use wm_control::render::{CursorSpeed, cursor_speed, set_cursor_speed};
            if let Some(text) = a.str(&["speed"]).filter(|s| !s.trim().is_empty()) {
                let speed = CursorSpeed::parse(&text)
                    .ok_or_else(|| anyhow!("unknown cursor speed \"{text}\" (normal, instant)"))?;
                set_cursor_speed(speed);
            }
            Ok(Out::text(format!(
                "AI arrow speed: {} (normal glides smoothly, instant jumps straight to each point).",
                cursor_speed().name()
            )))
        }
        o => bail!("unknown Control action \"{o}\" (status, release, dock, undock, cursor_speed)"),
    }
}

fn secs_to_ms(a: &Args, d: f64) -> Result<u64> {
    let s = a.f64(&["timeout"])?.unwrap_or(d);
    if !(s > 0.0 && s <= 3600.0) {
        bail!("timeout must be between 0 and 3600 seconds");
    }
    Ok((s * 1000.0) as u64)
}

fn powershell(a: &Args) -> Result<String> {
    let cmd = a.req_str(&["command"])?;
    let timeout = secs_to_ms(a, 30.0)?;
    let cwd = a.str(&["cwd"]);
    let (out, err, code) = wm_sys::shell::powershell(&cmd, timeout, cwd.as_deref())?;
    let mut s = String::new();
    s.push_str("Response: ");
    s.push_str(out.trim_end());
    if !err.trim().is_empty() {
        if !out.trim().is_empty() {
            s.push('\n');
        }
        s.push_str("Errors:\n");
        s.push_str(err.trim_end());
    }
    s.push_str(&format!("\nStatus Code: {code}"));
    Ok(s)
}

fn terminal(a: &Args) -> Result<String> {
    let action = a.str_or(&["action"], "run").to_ascii_lowercase();
    let session = a.str_or(&["session"], "default");
    match action.as_str() {
        "run" | "exec" => {
            let cmd = a.req_str(&["command", "text"])?;
            let timeout = secs_to_ms(a, 30.0)?;
            let (out, code, timed_out) = wm_sys::terminal::run(&session, &cmd, timeout)?;
            let mut s = out.trim_end().to_string();
            if timed_out {
                s.push_str(&format!(
                    "\n[still running after {}s in session \"{session}\"; use action=read to get more output or action=interrupt to stop it]",
                    timeout / 1000
                ));
            } else {
                s.push_str(&format!("\n[exit {code}, session \"{session}\"]"));
            }
            Ok(s)
        }
        "read" => {
            let wait = a.u32_or(&["wait_ms"], 0)? as u64;
            let out = wm_sys::terminal::read(&session, wait)?;
            Ok(if out.is_empty() { format!("[no new output in session \"{session}\"]") } else { out })
        }
        "interrupt" | "stop" => wm_sys::terminal::interrupt(&session),
        "list" => {
            let l = wm_sys::terminal::list();
            if l.is_empty() {
                return Ok("No terminal sessions.".into());
            }
            Ok(l.into_iter()
                .map(|(n, pid, busy)| format!("{n}  pid {pid}  {}", if busy { "busy" } else { "idle" }))
                .collect::<Vec<_>>()
                .join("\n"))
        }
        "close" => wm_sys::terminal::close(&session),
        o => bail!("unknown Terminal action \"{o}\""),
    }
}

/// ShellExecuteW(open, file, params) — used to open URLs / browsers.
pub fn shell_open(file: &str, params: Option<&str>) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;
    let verb = wide("open");
    let f = wide(file);
    let p = params.map(wide);
    let r = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(f.as_ptr()),
            p.as_ref().map(|v| PCWSTR(v.as_ptr())).unwrap_or(PCWSTR::null()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (r.0 as isize) <= 32 {
        bail!("ShellExecute failed for {file} (code {})", r.0 as isize);
    }
    Ok(())
}
