//! Lazily created, process-wide services kept warm for the server lifetime.

use std::sync::{Arc, OnceLock};

use crossbeam_channel::{Sender, unbounded};
use serde_json::json;
use wm_capture::Capturer;
use wm_control::{ControlConfig, Controller};
use wm_uia::Uia;

static CAPTURER: OnceLock<Capturer> = OnceLock::new();
static CONTROLLER: OnceLock<Option<Arc<Controller>>> = OnceLock::new();
static UIA: OnceLock<Result<Uia, String>> = OnceLock::new();
static DESKTOP: OnceLock<Sender<Box<dyn FnOnce() + Send>>> = OnceLock::new();

pub fn capturer() -> &'static Capturer {
    CAPTURER.get_or_init(Capturer::new)
}

/// Start `winmcp --cursor-guard <pid>`, which restores the system pointer once this process
/// exits. MCP hosts often run servers in a kill-on-close job, so the guard first tries to break
/// away from it; otherwise it would die together with the server it is meant to clean up after.
fn spawn_cursor_guard() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let Ok(exe) = std::env::current_exe() else { return };
    wm_control::syscursor::init_marker();
    let start = |flags: u32| {
        Command::new(&exe)
            .args(["--cursor-guard", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags)
            .spawn()
    };
    if start(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).is_err() {
        let _ = start(CREATE_NO_WINDOW);
    }
}

/// None when disabled with WINMCP_CONTROL=0.
pub fn controller() -> Option<&'static Arc<Controller>> {
    CONTROLLER
        .get_or_init(|| {
            if !wm_core::util::env_bool("WINMCP_CONTROL", true) {
                return None;
            }
            let cfg = ControlConfig::from_env();
            if cfg.overlay && cfg.hide_cursor {
                spawn_cursor_guard();
            }
            let c = Controller::start(cfg);
            c.subscribe(Box::new(|ev| {
                crate::send(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/message",
                    "params": {"level": "notice", "logger": "windows-mcp.control", "data": ev},
                }));
            }));
            Some(c)
        })
        .as_ref()
}

pub fn uia() -> anyhow::Result<&'static Uia> {
    match UIA.get_or_init(|| Uia::new().map_err(|e| e.to_string())) {
        Ok(u) => Ok(u),
        Err(e) => anyhow::bail!("UI Automation unavailable: {e}"),
    }
}

/// Run a job on the single desktop worker thread (FIFO).
pub fn on_desktop(job: Box<dyn FnOnce() + Send>) {
    let tx = DESKTOP.get_or_init(|| {
        let (tx, rx) = unbounded::<Box<dyn FnOnce() + Send>>();
        std::thread::Builder::new()
            .name("winmcp-desktop".into())
            .spawn(move || {
                wm_core::win::init_process();
                for job in rx {
                    // A panic in one tool must not kill the worker.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .expect("spawn desktop worker");
        tx
    });
    let _ = tx.send(job);
}

/// Warm everything up off the request path so the first real call is fast.
pub fn start_background() {
    std::thread::Builder::new()
        .name("winmcp-warm".into())
        .spawn(|| {
            let _ = controller();
            capturer().warm_up();
            let _ = uia();
        })
        .ok();
    std::thread::Builder::new()
        .name("winmcp-warm-shell".into())
        .spawn(wm_sys::shell::warm_up)
        .ok();
}

pub fn shutdown() {
    if let Some(Some(c)) = CONTROLLER.get() {
        c.shutdown();
    }
}
