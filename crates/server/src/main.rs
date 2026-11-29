//! winmcp — fast Windows desktop MCP server (stdio JSON-RPC, one message per line).
//!
//! Threads: the reader (this thread) parses requests; desktop tools run in
//! order on one desktop worker under the control lease; system tools run on
//! their own short-lived threads; stdout is a mutex-guarded line writer.

mod args;
mod desktop;
mod format;
mod services;
mod system;
mod tools;

use std::io::{BufRead, Write};
use std::sync::OnceLock;

use parking_lot::Mutex;
use serde_json::{Value, json};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn out() -> &'static Mutex<std::io::Stdout> {
    static O: OnceLock<Mutex<std::io::Stdout>> = OnceLock::new();
    O.get_or_init(|| Mutex::new(std::io::stdout()))
}

pub fn send(v: &Value) {
    let mut s = serde_json::to_string(v).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    let mut o = out().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.flush();
}

pub fn reply(id: &Value, result: Value) {
    send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

pub fn reply_err(id: &Value, code: i64, msg: &str) {
    send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}}));
}

pub fn log_debug(msg: &str) {
    if wm_core::util::env_bool("WINMCP_DEBUG", false) {
        eprintln!("[winmcp] {msg}");
    }
}

const INSTRUCTIONS: &str = "Fast Windows desktop control (Rust). Look with Screenshot (fast image; hides the Claude window by default) or Snapshot (UI Automation tree with [#id] element ids). Act with Click/Type/Scroll/Move/Shortcut using loc=[x,y] or id=N from the latest Snapshot, or run several steps in one call with Actions. Element runs UIA patterns (invoke, toggle, set_value, ...) without moving the mouse. App launches/switches/docks windows, Browser and Terminal drive browsers and shells. Coordinates are physical screen pixels. While the AI acts an orange border is shown and the user's physical input is paused; moving the mouse hands control back to the user (tool calls then fail with USER_CONTROL until they stop).";

fn main() {
    // Guard mode (started by services::controller): wait for the server to exit, then make
    // sure the system pointer is visible again even if the server was killed mid-lease.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--cursor-guard") {
        if let Some(pid) = args.get(2).and_then(|p| p.parse().ok()) {
            wm_control::syscursor::guard(pid);
        }
        return;
    }
    wm_core::win::init_process();
    services::start_background();

    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let mut line = String::new();
    loop {
        line.clear();
        match lock.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(t) {
            Ok(v) => v,
            Err(e) => {
                send(&json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("parse error: {e}")}}));
                continue;
            }
        };
        if let Value::Array(batch) = msg {
            for m in batch {
                handle(m);
            }
        } else {
            handle(msg);
        }
    }
    services::shutdown();
}

fn handle(msg: Value) {
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("").to_string();
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let Some(id) = id else {
        // Notification: notifications/initialized, notifications/cancelled, ...
        return;
    };
    match method.as_str() {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let proto = if PROTOCOLS.contains(&asked) { asked } else { PROTOCOLS[1] };
            reply(
                &id,
                json!({
                    "protocolVersion": proto,
                    "capabilities": {"tools": {"listChanged": false}, "logging": {}},
                    "serverInfo": {"name": "winmcp", "title": "Windows MCP (Rust)", "version": VERSION},
                    "instructions": INSTRUCTIONS,
                }),
            );
        }
        "ping" => reply(&id, json!({})),
        "logging/setLevel" => reply(&id, json!({})),
        "tools/list" => reply(&id, json!({"tools": tools::list()})),
        "resources/list" => reply(&id, json!({"resources": []})),
        "resources/templates/list" => reply(&id, json!({"resourceTemplates": []})),
        "prompts/list" => reply(&id, json!({"prompts": []})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let arguments = match params.get("arguments") {
                Some(Value::Object(m)) => m.clone(),
                _ => serde_json::Map::new(),
            };
            tools::call(id, name, arguments);
        }
        _ => reply_err(&id, -32601, &format!("method not found: {method}")),
    }
}
