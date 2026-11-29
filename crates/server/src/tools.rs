//! Tool catalogue (schemas) and dispatch.

use serde_json::{Map, Value, json};
use wm_core::Stopwatch;

use crate::args::Args;
use crate::services;

/// One tool result: text blocks plus optional images (base64, mime).
#[derive(Default)]
pub struct Out {
    pub text: Vec<String>,
    pub images: Vec<(String, &'static str)>,
    pub is_error: bool,
}

impl Out {
    pub fn text(s: impl Into<String>) -> Self {
        Self { text: vec![s.into()], ..Default::default() }
    }
    pub fn error(s: impl Into<String>) -> Self {
        Self { text: vec![s.into()], is_error: true, ..Default::default() }
    }
}

pub type ToolResult = anyhow::Result<Out>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Takes the control lease (border + input suppression), runs serialised.
    Desktop,
    /// Runs immediately on its own thread, no lease.
    System,
}

struct ToolDef {
    name: &'static str,
    kind: Kind,
    read_only: bool,
    description: &'static str,
    schema: fn() -> Value,
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": true})
}

const POINT: &str = "[x, y] in physical screen pixels";

fn defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "Control",
            kind: Kind::System,
            read_only: false,
            description: "Desktop control status and the watch-me workflow. action=status: owner of the desktop (ai/user/ready/takeover_pending/unavailable), wait_seconds, displays (index, bounds, work area, DPI scale), cursor, foreground window. action=release: end the AI lease now (border fades, user input restored). action=dock: dock the Claude window to the right (or left) of the screen at its minimum width so the user can watch while you work; action=undock: maximize it again. action=cursor_speed: show or set (speed) how the on-screen AI arrow moves, normal (smooth glide, the default) or instant (jumps); it never delays the real input. Never takes the lease.",
            schema: || {
                obj(
                    json!({
                        "action": {"type": "string", "enum": ["status", "release", "dock", "undock", "cursor_speed"], "default": "status"},
                        "speed": {"type": "string", "enum": ["normal", "instant"], "description": "With action=cursor_speed: the AI arrow speed to use from now on."},
                        "side": {"type": "string", "enum": ["right", "left"], "default": "right"},
                        "width": {"type": "integer", "description": "Docked width in physical px (default 768, Claude's minimum)."},
                        "window": {"type": "string", "description": "Window to dock instead of Claude (title, process or hwnd)."}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Screenshot",
            kind: Kind::Desktop,
            read_only: true,
            description: "Fast screenshot (a few ms) with cursor position, displays and the window list. By default the Claude window is silently left out: its area shows whatever is behind it (pass hide=[] to include it). window=\"name\" captures one app window even when other windows cover it. display=[0] or region=[left,top,right,bottom] limit the area. The image may be downscaled; the text says how to map image pixels back to screen coordinates for Click/Move/Scroll.",
            schema: || {
                obj(
                    json!({
                        "window": {"type": "string", "description": "Capture only this window (title, process name, or hwnd)."},
                        "display": {"type": "array", "items": {"type": "integer"}, "description": "Zero-based display indices."},
                        "region": {"type": "array", "items": {"type": "integer"}, "description": "[left, top, right, bottom] virtual-desktop px."},
                        "hide": {"type": "array", "items": {"type": "string"}, "description": "Process names to hide silently (default [\"claude\"]; [] hides nothing)."},
                        "annotate": {"type": "boolean", "default": false, "description": "Draw the cursor marker (and grid if set)."},
                        "grid": {"type": "array", "items": {"type": "integer"}, "description": "[columns, rows] reference grid (implies annotate)."},
                        "format": {"type": "string", "enum": ["png", "jpeg"], "default": "png"},
                        "quality": {"type": "integer", "default": 80, "description": "JPEG quality."},
                        "scale": {"type": "number", "description": "Extra downscale 0.1-1.0."}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Snapshot",
            kind: Kind::Desktop,
            read_only: true,
            description: "Inspect the screen through UI Automation: focused and opened windows plus a tree of interactive and scrollable elements of the focused app (and taskbar/menus/popups), each as `[#id] (x,y) type \"name\"  [action: ...]`. Use id=N with Click/Type/Scroll/Move/Element. window=\"name\" (or a list) inspects specific windows instead. use_dom=true returns the web page elements and text of a browser. use_vision=true adds a screenshot with numbered element boxes. Call this before acting on an app you have not inspected yet.",
            schema: || {
                obj(
                    json!({
                        "window": {"description": "Window(s) to inspect: title, process name or hwnd; string or list."},
                        "use_vision": {"type": "boolean", "default": false},
                        "annotate": {"type": "boolean", "default": true, "description": "With use_vision: draw element boxes and ids."},
                        "use_dom": {"type": "boolean", "default": false},
                        "region": {"type": "array", "items": {"type": "integer"}, "description": "[left, top, right, bottom]: only elements in this rect."},
                        "display": {"type": "array", "items": {"type": "integer"}},
                        "max_elements": {"type": "integer", "description": "Element budget (default 500)."},
                        "hide": {"type": "array", "items": {"type": "string"}, "description": "Processes to ignore and hide in the image (default [\"claude\"])."}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Click",
            kind: Kind::Desktop,
            read_only: false,
            description: "Click at loc=[x,y] or on element id=N from the latest Snapshot. button left/right/middle; clicks 0=hover, 1=single, 2=double, 3=triple; modifiers e.g. [\"ctrl\"] or [\"shift\"] held during the click.",
            schema: || {
                obj(
                    json!({
                        "loc": {"type": "array", "items": {"type": "integer"}, "description": POINT},
                        "id": {"type": "integer", "description": "Element id from Snapshot (alias: label)."},
                        "button": {"type": "string", "enum": ["left", "right", "middle"], "default": "left"},
                        "clicks": {"type": "integer", "default": 1},
                        "modifiers": {"type": "array", "items": {"type": "string"}}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Type",
            kind: Kind::Desktop,
            read_only: false,
            description: "Type text. With loc or id it clicks there first; without them it types into the focused element. clear=true selects all and deletes first; caret_position start/end moves the caret first; press_enter=true submits. paste=true pastes through the clipboard (restored afterwards).",
            schema: || {
                obj(
                    json!({
                        "text": {"type": "string"},
                        "loc": {"type": "array", "items": {"type": "integer"}, "description": POINT},
                        "id": {"type": "integer", "description": "Element id (alias: label)."},
                        "clear": {"type": "boolean", "default": false},
                        "caret_position": {"type": "string", "enum": ["start", "idle", "end"], "default": "idle"},
                        "press_enter": {"type": "boolean", "default": false},
                        "paste": {"type": "boolean", "default": false}
                    }),
                    &["text"],
                )
            },
        },
        ToolDef {
            name: "Scroll",
            kind: Kind::Desktop,
            read_only: false,
            description: "Scroll at loc=[x,y], element id=N, or the current cursor position. direction up/down/left/right; amount = wheel notches (1 notch ≈ 3 lines).",
            schema: || {
                obj(
                    json!({
                        "loc": {"type": "array", "items": {"type": "integer"}, "description": POINT},
                        "id": {"type": "integer"},
                        "direction": {"type": "string", "enum": ["up", "down", "left", "right"], "default": "down"},
                        "amount": {"type": "integer", "default": 3, "description": "Wheel notches (alias: wheel_times)."}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Move",
            kind: Kind::Desktop,
            read_only: false,
            description: "Move the mouse to loc=[x,y] or element id=N (hover). drag=true drags with the left button from from_loc (or the current position) to the target; duration (seconds, 0-10) slows the drag down.",
            schema: || {
                obj(
                    json!({
                        "loc": {"type": "array", "items": {"type": "integer"}, "description": POINT},
                        "id": {"type": "integer"},
                        "drag": {"type": "boolean", "default": false},
                        "from_loc": {"type": "array", "items": {"type": "integer"}},
                        "duration": {"type": "number"}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Shortcut",
            kind: Kind::Desktop,
            read_only: false,
            description: "Press a key or chord, e.g. \"enter\", \"ctrl+c\", \"ctrl+shift+esc\", \"alt+tab\", \"win+r\", \"f5\", \"ctrl+plus\". repeat presses it several times.",
            schema: || {
                obj(
                    json!({
                        "keys": {"type": "string", "description": "Chord (alias: shortcut)."},
                        "repeat": {"type": "integer", "default": 1}
                    }),
                    &["keys"],
                )
            },
        },
        ToolDef {
            name: "Actions",
            kind: Kind::Desktop,
            read_only: false,
            description: "Run several input steps in ONE call (fast, fewer round trips). steps is a list of objects, each with \"do\": click | double_click | right_click | hover | type | key | scroll | drag | wait | element, plus that step's fields: loc or id, text, clear, press_enter, keys, direction, amount, from_loc/to (drag), ms (wait), action/value (element), modifiers. Example: [{\"do\":\"click\",\"id\":4},{\"do\":\"type\",\"text\":\"hello\",\"press_enter\":true},{\"do\":\"wait\",\"ms\":300},{\"do\":\"key\",\"keys\":\"ctrl+s\"}]. screenshot=true appends a screenshot taken after the last step.",
            schema: || {
                obj(
                    json!({
                        "steps": {"type": "array", "items": {"type": "object"}},
                        "stop_on_error": {"type": "boolean", "default": true},
                        "screenshot": {"type": "boolean", "default": false}
                    }),
                    &["steps"],
                )
            },
        },
        ToolDef {
            name: "Element",
            kind: Kind::Desktop,
            read_only: false,
            description: "Operate a Snapshot element through UI Automation patterns, without moving the mouse (works in background windows): get (details, value, text), invoke, toggle, expand, collapse, select, add_to_selection, set_value (value=text), set_range (value=number), focus, scroll_into_view.",
            schema: || {
                obj(
                    json!({
                        "id": {"type": "integer"},
                        "action": {"type": "string", "enum": ["get", "invoke", "toggle", "expand", "collapse", "select", "add_to_selection", "set_value", "set_range", "focus", "scroll_into_view"], "default": "get"},
                        "value": {"description": "Text for set_value, number for set_range."}
                    }),
                    &["id"],
                )
            },
        },
        ToolDef {
            name: "WaitFor",
            kind: Kind::Desktop,
            read_only: true,
            description: "Wait (polling cheaply inside the tool) until a condition holds: active_window (foreground title matches window or text), window_exists, window_closed, element_exists (an element whose name/value contains text, optionally in window), focused_element (focused element matches text), text_exists (text in window titles or element names/values). timeout seconds (default 10, max 120), interval seconds (default 0.1).",
            schema: || {
                obj(
                    json!({
                        "condition": {"type": "string", "enum": ["active_window", "window_exists", "window_closed", "element_exists", "focused_element", "text_exists"]},
                        "text": {"type": "string"},
                        "window": {"type": "string", "description": "Window title/process (alias: window_name)."},
                        "timeout": {"type": "number", "default": 10},
                        "interval": {"type": "number", "default": 0.1}
                    }),
                    &["condition"],
                )
            },
        },
        ToolDef {
            name: "Wait",
            kind: Kind::System,
            read_only: true,
            description: "Pause for a number of seconds (fractions allowed), e.g. while an app loads.",
            schema: || obj(json!({"seconds": {"type": "number", "description": "Alias: duration."}}), &[]),
        },
        ToolDef {
            name: "App",
            kind: Kind::Desktop,
            read_only: false,
            description: "Apps and windows. action=launch (Start-menu name, or path+args+cwd for an executable; waits for its window), switch (bring a window to the front), resize/move (loc=[x,y], size=[w,h]), minimize, maximize, restore, close, dock (side, width), list (open windows; apps=true lists Start-menu apps).",
            schema: || {
                obj(
                    json!({
                        "action": {"type": "string", "enum": ["launch", "switch", "resize", "move", "minimize", "maximize", "restore", "close", "dock", "list"], "default": "launch", "description": "Alias: mode."},
                        "name": {"type": "string", "description": "App name (launch) or window title/process/hwnd (others)."},
                        "path": {"type": "string", "description": "Executable to launch (alias: executable)."},
                        "args": {"type": "array", "items": {"type": "string"}},
                        "cwd": {"type": "string"},
                        "loc": {"type": "array", "items": {"type": "integer"}, "description": "[x, y] (alias: window_loc)."},
                        "size": {"type": "array", "items": {"type": "integer"}, "description": "[width, height] (alias: window_size)."},
                        "side": {"type": "string", "enum": ["right", "left"], "default": "right"},
                        "width": {"type": "integer"},
                        "apps": {"type": "boolean", "default": false},
                        "wait_ms": {"type": "integer", "default": 8000}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Browser",
            kind: Kind::Desktop,
            read_only: false,
            description: "Drive a web browser (Chrome, Edge, Firefox). action=open (url in a new window of browser or the default browser), navigate (url in the current tab), back, forward, reload, new_tab (optional url), close_tab, tabs (list), switch_tab (index), url (current address), read (visible page text). window picks the browser window (default: the foreground or most recent browser window).",
            schema: || {
                obj(
                    json!({
                        "action": {"type": "string", "enum": ["open", "navigate", "back", "forward", "reload", "new_tab", "close_tab", "tabs", "switch_tab", "url", "read"]},
                        "url": {"type": "string"},
                        "index": {"type": "integer"},
                        "window": {"type": "string"},
                        "browser": {"type": "string", "enum": ["default", "chrome", "edge", "firefox"], "default": "default"},
                        "max_chars": {"type": "integer", "default": 20000}
                    }),
                    &["action"],
                )
            },
        },
        ToolDef {
            name: "Terminal",
            kind: Kind::System,
            read_only: false,
            description: "Shells. action=run executes a command in a persistent hidden PowerShell session (cwd, variables and modules persist between calls; session names separate them); if it times out it keeps running and action=read returns later output; interrupt stops it; list/close manage sessions. action=send types text (plus Enter) into a visible terminal window (Windows Terminal, PowerShell, cmd) and returns its screen; action=screen reads a visible terminal window's text.",
            schema: || {
                obj(
                    json!({
                        "action": {"type": "string", "enum": ["run", "read", "interrupt", "list", "close", "send", "screen"], "default": "run"},
                        "command": {"type": "string"},
                        "session": {"type": "string", "default": "default"},
                        "timeout": {"type": "number", "default": 30, "description": "Seconds."},
                        "window": {"type": "string", "description": "Terminal window for send/screen (default: foreground or most recent terminal)."},
                        "text": {"type": "string", "description": "Text for send (alias: command)."},
                        "enter": {"type": "boolean", "default": true},
                        "wait_ms": {"type": "integer", "default": 400, "description": "send: wait before reading the screen back."},
                        "max_chars": {"type": "integer", "default": 6000}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "PowerShell",
            kind: Kind::System,
            read_only: false,
            description: "Run a PowerShell command in a fresh process (a warm standby keeps it fast) and return its output and exit code. For state that persists between calls use Terminal action=run.",
            schema: || {
                obj(
                    json!({
                        "command": {"type": "string"},
                        "timeout": {"type": "number", "default": 30, "description": "Seconds."},
                        "cwd": {"type": "string"}
                    }),
                    &["command"],
                )
            },
        },
        ToolDef {
            name: "FileSystem",
            kind: Kind::System,
            read_only: false,
            description: "Files: mode read (offset/limit lines), write (append=true to append), copy, move, delete (recursive for non-empty dirs), list (pattern filter), search (glob), info. Relative paths resolve from the Desktop.",
            schema: || {
                obj(
                    json!({
                        "mode": {"type": "string", "enum": ["read", "write", "copy", "move", "delete", "list", "search", "info"]},
                        "path": {"type": "string"},
                        "destination": {"type": "string"},
                        "content": {"type": "string"},
                        "pattern": {"type": "string"},
                        "recursive": {"type": "boolean", "default": false},
                        "append": {"type": "boolean", "default": false},
                        "overwrite": {"type": "boolean", "default": false},
                        "offset": {"type": "integer"},
                        "limit": {"type": "integer"}
                    }),
                    &["mode", "path"],
                )
            },
        },
        ToolDef {
            name: "Clipboard",
            kind: Kind::System,
            read_only: false,
            description: "Clipboard text: mode get or set (text).",
            schema: || {
                obj(
                    json!({"mode": {"type": "string", "enum": ["get", "set"], "default": "get"}, "text": {"type": "string"}}),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Process",
            kind: Kind::System,
            read_only: false,
            description: "Processes: mode list (name filter, sort_by memory|cpu|name, limit) or kill (pid or exact name, force).",
            schema: || {
                obj(
                    json!({
                        "mode": {"type": "string", "enum": ["list", "kill"], "default": "list"},
                        "name": {"type": "string"},
                        "pid": {"type": "integer"},
                        "sort_by": {"type": "string", "enum": ["memory", "cpu", "name"], "default": "memory"},
                        "limit": {"type": "integer", "default": 20},
                        "force": {"type": "boolean", "default": false}
                    }),
                    &[],
                )
            },
        },
        ToolDef {
            name: "Registry",
            kind: Kind::System,
            read_only: false,
            description: "Windows Registry: mode get/set/delete/list. Paths like \"HKCU:\\\\Software\\\\MyApp\" or \"HKLM:\\\\SOFTWARE\\\\...\". type String|ExpandString|Binary|DWord|MultiString|QWord for set; delete without name deletes the key.",
            schema: || {
                obj(
                    json!({
                        "mode": {"type": "string", "enum": ["get", "set", "delete", "list"]},
                        "path": {"type": "string"},
                        "name": {"type": "string"},
                        "value": {"type": "string"},
                        "type": {"type": "string", "enum": ["String", "ExpandString", "Binary", "DWord", "MultiString", "QWord"], "default": "String"}
                    }),
                    &["mode", "path"],
                )
            },
        },
    ]
}

pub fn list() -> Vec<Value> {
    defs()
        .into_iter()
        .map(|d| {
            json!({
                "name": d.name,
                "description": d.description,
                "inputSchema": (d.schema)(),
                "annotations": {
                    "readOnlyHint": d.read_only,
                    "destructiveHint": !d.read_only && !matches!(d.name, "Wait" | "Control" | "Scroll" | "Move"),
                    "openWorldHint": matches!(d.name, "Browser" | "PowerShell" | "Terminal"),
                },
            })
        })
        .collect()
}

/// Terminal actions that drive visible windows need the desktop lease.
fn kind_of(name: &str, args: &Map<String, Value>) -> Option<Kind> {
    let def = defs().into_iter().find(|d| d.name.eq_ignore_ascii_case(name))?;
    if def.name == "Terminal" {
        let a = args.get("action").and_then(Value::as_str).unwrap_or("run");
        if a == "send" || a == "screen" {
            return Some(Kind::Desktop);
        }
    }
    Some(def.kind)
}

fn canonical(name: &str) -> Option<&'static str> {
    // Accept a few names of the Python server too.
    let n = match name {
        "ControlStatus" | "DisplayInventory" => "Control",
        "MultiSelect" | "MultiEdit" => "Actions",
        other => other,
    };
    defs().into_iter().find(|d| d.name.eq_ignore_ascii_case(n)).map(|d| d.name)
}

pub fn call(id: Value, name: String, args: Map<String, Value>) {
    let Some(canon) = canonical(&name) else {
        crate::reply_err(&id, -32602, &format!("Unknown tool: {name}"));
        return;
    };
    let args = translate_legacy(&name, args);
    let kind = kind_of(canon, &args).unwrap_or(Kind::System);
    let job = move || {
        let sw = Stopwatch::start();
        let res = run_tool(canon, kind, &args);
        let ms = sw.ms();
        crate::log_debug(&format!("{canon} {}", wm_core::util::fmt_ms(ms)));
        crate::reply(&id, render(res, ms));
    };
    match kind {
        Kind::Desktop => services::on_desktop(Box::new(job)),
        Kind::System => {
            std::thread::Builder::new().name(format!("winmcp-{canon}")).spawn(job).ok();
        }
    }
}

/// Map legacy Python tool arguments onto the new tools.
fn translate_legacy(name: &str, mut args: Map<String, Value>) -> Map<String, Value> {
    match name {
        "ControlStatus" | "DisplayInventory" => {
            args.insert("action".into(), json!("status"));
        }
        "MultiSelect" => {
            let press_ctrl = Args(&args).bool(&["press_ctrl"], true).unwrap_or(true);
            let mods = if press_ctrl { json!(["ctrl"]) } else { json!([]) };
            let mut steps = Vec::new();
            if let Ok(Some(locs)) = Args(&args).array(&["locs"]) {
                for l in locs {
                    steps.push(json!({"do": "click", "loc": l, "modifiers": mods}));
                }
            }
            if let Ok(Some(labels)) = Args(&args).array(&["labels"]) {
                for l in labels {
                    steps.push(json!({"do": "click", "id": l, "modifiers": mods}));
                }
            }
            args = Map::new();
            args.insert("steps".into(), Value::Array(steps));
        }
        "MultiEdit" => {
            let mut steps = Vec::new();
            if let Ok(Some(locs)) = Args(&args).array(&["locs"]) {
                for l in locs {
                    if let Value::Array(a) = l {
                        if a.len() == 3 {
                            steps.push(json!({"do": "type", "loc": [a[0], a[1]], "text": a[2], "clear": true}));
                        }
                    }
                }
            }
            if let Ok(Some(labels)) = Args(&args).array(&["labels"]) {
                for l in labels {
                    if let Value::Array(a) = l {
                        if a.len() == 2 {
                            steps.push(json!({"do": "type", "id": a[0], "text": a[1], "clear": true}));
                        }
                    }
                }
            }
            args = Map::new();
            args.insert("steps".into(), Value::Array(steps));
        }
        _ => {}
    }
    args
}

fn run_tool(name: &'static str, kind: Kind, args: &Map<String, Value>) -> ToolResult {
    let a = Args(args);
    if kind == Kind::Desktop {
        return crate::desktop::run(name, &a);
    }
    crate::system::run(name, &a)
}

fn render(res: ToolResult, ms: f64) -> Value {
    let footer = format!("[winmcp {}]", wm_core::util::fmt_ms(ms));
    match res {
        Ok(out) => {
            let mut content = Vec::new();
            let mut text = out.text.join("\n");
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&footer);
            content.push(json!({"type": "text", "text": text}));
            for (data, mime) in out.images {
                content.push(json!({"type": "image", "data": data, "mimeType": mime}));
            }
            json!({"content": content, "isError": out.is_error})
        }
        Err(e) => {
            // Gate errors carry the JSON contract as their message.
            let msg = match e.downcast_ref::<wm_core::GateError>() {
                Some(g) => g.json.clone(),
                None => format!("{e:#}"),
            };
            json!({"content": [{"type": "text", "text": format!("{msg}\n{footer}")}], "isError": true})
        }
    }
}
