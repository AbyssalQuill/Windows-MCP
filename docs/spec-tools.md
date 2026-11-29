# Windows MCP (Rust rewrite) — Tool Surface & Non-Overlay Services Spec

Reference implementation: the patched Python `windows_mcp/` package (FastMCP). Files covered: `__main__.py`, `tools/*.py`, `desktop/service.py|views.py|utils.py|screenshot.py`, `tree/*.py`, the parts of `uia/` that tree/service use, `vdm/`, `powershell/`, `filesystem/`, `process/`, `registry/`, `notifications/`, `infrastructure/{thread_affinity,analytics,security}.py`, `tools/control_notifications.py` (gate only). Overlay rendering (`control_overlay*`, `flash_overlay`, hooks) is out of scope except for the capture hand-off.

Line refs are `file:line` in the Python tree.

---

## 0. Process, transport, threading

| Item | Python behaviour | Rust note |
|---|---|---|
| Entry | `windows-mcp serve [--transport stdio|sse|streamable-http] [--host localhost] [--port 8000] [--debug] [--config PATH] [--auth-key] [--allow-insecure-remote] [--ip-allowlist] [--tools A,B] [--exclude-tools A,B] [--cors-origins] [--ssl-certfile/--ssl-keyfile] [--oauth-client-id/--oauth-client-secret] [--stateless-http]` (`__main__.py:534-833`). Other subcommands: `install`, `uninstall`, `auth`. | Only `serve --transport stdio` is used by the user's Claude Code. Implement stdio first; HTTP optional. |
| Server name / instructions | `FastMCP(name="windows-mcp", instructions="\nWindows MCP server provides tools to interact directly with the Windows desktop,\nthus enabling to operate the desktop on the user's behalf.\n")` | Keep name `windows-mcp`. |
| Config | `~/.windows-mcp/config.toml` (`[server]`, `[security]`, `[tools] exclude=[..]`, `[control] mouse_takeover_units=120, mouse_takeover_pixels=120`). CLI/env beats config. | |
| Tool filter | `--tools` keeps only listed + always `ControlStatus`; `--exclude-tools` removes listed but never `ControlStatus` (`__main__.py:430-476`). | |
| Telemetry | PostHog analytics on unless `ANONYMIZED_TELEMETRY=false` (`__main__.py:324`). Every tool wrapped by `with_analytics`. | Drop. |
| Event loop | `WindowsSelectorEventLoopPolicy` + self-pipe guard (asyncio busy-loop bug after session lock, `infrastructure/eventloop.py`). | N/A in Rust (use tokio or a plain blocking stdio loop). |
| UIA thread | One dedicated worker `ThreadPoolExecutor(max_workers=1, "windows-mcp-uia")`, created at import; `windows_mcp.uia` imported on it so the `IUIAutomation` client lives in that (comtypes default = STA) apartment (`infrastructure/thread_affinity.py`). | Recommended: dedicated **MTA** thread(s) for the UIA client (MS guidance for clients), `CUIAutomation8`. Can parallelise per-window traversal on MTA. |
| Which tools run on the UIA thread | `run_sync_in_thread=False`: **App, Snapshot, Click, Type, Scroll, Move, WaitFor, MultiSelect, MultiEdit**; Scrape hops only its DOM capture via `run_uia_affine`. All others (`Screenshot, Shortcut, Wait, PowerShell, FileSystem, Clipboard, Process, Notification, Registry, DisplayInventory`) run in `asyncio.to_thread` generic pool. `ControlStatus` is undecorated sync. | |
| Global serialisation | `ControlToolGate` middleware: **every tool except `ControlStatus` takes one `asyncio.Lock`** → tool calls are strictly serial. While waiting for the lock it polls ownership every 100 ms and rejects if state ∉ {`ready`,`ai`} (`tools/control_notifications.py:203-275`). | Keep serial semantics; ControlStatus bypasses. |
| DPI | `SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE=2)` at `uia` import (`uia/core.py:1784`); fallback `SetProcessDPIAware()`. All coordinates everywhere = **physical virtual-desktop pixels**. | Use manifest / `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` before any window/UIA call. |
| Watchdog | UIA focus-changed event STA thread, off unless `WINDOWS_MCP_WATCHDOG ∈ {on,1,true,yes,enabled}`; only logs (`__main__.py:172-245`). | Skip. |

### 0.1 Control gate (tool-facing contract only)

- Before a tool: `controller.begin_call(name)` (off-loop thread; waits for visible AI indicator ack), `checkpoint(token)`; after: `end_call(token)`.
- Every input primitive calls `owner.checkpoint_current()` before and `owner.record_step_current()` after (per click, per char, per wheel notch, per mouse-move step). A user takeover between steps raises `ControlBlocked`.
- Blocked error = MCP tool error whose text is JSON: `{"code": "<CODE>", "status": {...}}`. Codes: `USER_CONTROL` (state `user`), `TAKEOVER_PENDING`, `CONTROL_UNAVAILABLE`, `CONTROL_PREEMPTED` (status also gets `executed_steps:int`). `InputUnavailable` from the input ledger maps to `CONTROL_UNAVAILABLE` if state=`unavailable` else `CONTROL_PREEMPTED`.
- Push notifications: on state transition `→user` from `ready|ai|takeover_pending` sends MCP log message `level="notice", logger="windows-mcp.control", data={"event":"USER_CONTROL","status":...}`; `user→ready` sends `AI_CONTROL_AVAILABLE`. Batched 20 ms, sorted by generation, older generations dropped. Session TTL ∞ for stdio, 60 s for HTTP; reaper every 10 s.
- Held keys/buttons go through `owner.input_ledger.press(key_id, down_fn, up_fn, physical_down_probe)` / `.release(key_id)`; ids used: `"key:shift"`, `"key:ctrl"`, `"mouse:left"`. Ledger releases all holds when control leaves `ai`.

---

## 1. Tool catalogue (all 21)

Common coercions (Claude Desktop strips `anyOf`, so the model may send strings):
- `_as_loc` (input.py:40, multi.py:10): `None|list` passthrough, `str` → `json.loads`.
- Loose bool (`x is True or str.lower()=="true"`): Snapshot/Screenshot flags, FileSystem flags, MultiSelect.press_ctrl, Process.force, Scrape flags, Desktop.get_state.
- Strict bool `as_bool(v,name)` (desktop/utils.py:18): bool, or `"true"/"false"` (strip+casefold); else `ValueError("<name> must be true or false")`. Used by Type.clear/press_enter, Move.drag, WaitFor.use_dom.
- `_as_region`: list passthrough, str → `json.loads`.

Annotations below: RO=readOnlyHint, D=destructiveHint, I=idempotentHint, OW=openWorldHint.

### 1.1 ControlStatus
- Description: `Get desktop control owner and remaining user idle wait in seconds.` RO=T D=F I=T OW=F. No params.
- Returns dict (structured JSON): `{"state": "unavailable"|"ready"|"ai"|"user"|"takeover_pending", "generation": int, "wait_seconds": float}`; `wait_seconds = max(0, max(last_user,last_physical_event)+10.0-now)` only when `state=="user"`, else 0.0 (`desktop/control.py:142-155`).

### 1.2 App
- Description (exact): `Open/start/launch applications and manage windows. Keywords: open, start, launch, program, application, window, foreground, focus, resize. Four modes: 'launch' (opens an application by Start Menu name), 'launch_executable' (strictly launches one executable path with separated argv and optional cwd), 'resize' (adjusts a named or active window), and 'switch' (brings a specific window into focus).` RO=F D=T I=F OW=F.

| Param | Type | Default |
|---|---|---|
| mode | enum `launch`,`launch_executable`,`resize`,`switch` | `launch` |
| name | str? | null |
| window_loc | int[2]? | null |
| window_size | int[2]? | null |
| executable | str? | null |
| args | str[] \| JSON-string? | null |
| cwd | str? | null |

Validation: `executable/args/cwd` given with mode≠launch_executable → `ValueError('executable, args, and cwd require mode="launch_executable"')`. launch_executable without executable → `executable is required for mode="launch_executable"`; with name/window_* → `name, window_loc, and window_size are not supported for mode="launch_executable"`.

**launch_executable** (`tools/app.py:41-67`): `Path(executable).expanduser().resolve()` must be file (`Executable does not exist: <p>`); cwd must be dir (`Working directory does not exist: <p>`); args list of str (`args must be a list of strings`). `Popen([exe,*args], cwd, shell=False, stdin/out/err=DEVNULL, close_fds=True)` (no CREATE_NO_WINDOW). Returns `json.dumps({"pid":..,"executable":..,"args":[..],"cwd":..|null}, indent=2)`.

**launch** (`desktop/service.py:478-557`):
1. `get_apps_from_start_menu()`: PowerShell `Get-StartApps | ConvertTo-Csv -NoTypeInformation` → `{name.lower(): AppID}`; if empty, fallback scan `%PROGRAMDATA%\Microsoft\Windows\Start Menu\Programs\**\*.lnk` and `%APPDATA%\...\Programs\**\*.lnk` → `{basename.lower(): lnk_path}`. Then **always** a 2nd PowerShell: `(New-Object -ComObject Shell.Application).NameSpace('shell:::{4234d49b-0245-4df3-b780-3893943456e1}').Items() | Select-Object Name,@{n='AppID';e={$_.Path}} | ConvertTo-Csv -NoTypeInformation` (localized display names) merged with `setdefault`.
2. Fuzzy match `fuzzywuzzy.process.extractOne(name, keys, score_cutoff=70)` (default scorer `WRatio`, default processor `full_process` = lowercase + non-alnum→space + strip). None → `"{name.title()} not found in start menu."`.
3. If AppID is a path (`os.path.exists` or contains `\`): resolve leading `{KNOWNFOLDERID}\rest` via `SHGetKnownFolderPath` (`desktop/utils.py:57-89`), then PowerShell `Start-Process '<path>' -PassThru | Select-Object -ExpandProperty Id` → pid. Else (AUMID): PowerShell existence check `$folder=(New-Object -ComObject Shell.Application).NameSpace('shell:AppsFolder'); [bool]$folder.ParseName('<id>')` (`Invalid app identifier: <id>` if false), then PowerShell `Start-Process 'shell:AppsFolder\<id>'` (pid stays 0).
4. Wait: if pid>0 `uia.WindowControl(ProcessId=pid).Exists(maxSearchSeconds=10)`; if not found, `uia.WindowControl(RegexName="(?i).*<re.escape(name)>.*").Exists(10)`. **Both are full-depth (searchDepth=0xFFFFFFFF) UIA tree searches from the root, re-run every 0.5 s** → up to 20 s.
5. Returns `"{name.title()} launched."` or `"Launching {name.title()} sent, but window not detected yet."`; on non-zero PS status returns the PS response text. (Bug: `name=None` → AttributeError.)

**resize** (`desktop/service.py:444-476`): if `name` → `_find_window_by_name(name, refresh_state=True)` (= full `get_state()` with UI tree!) else `desktop_state.active_window` (from last state; `"No active window found"`). Minimized → `"<name> is minimized"`, maximized → `"<name> is maximized"` (returned as text, not error). Missing loc/size taken from current `BoundingRectangle`. `MoveWindow(hwnd,x,y,w,h,repaint=1)`. Returns `"<name> resized to {w}x{h} at {x},{y}."`.

**switch** (`desktop/service.py:559-584`): `_find_window_by_name(name)` (refresh only if `desktop_state` is None or has no windows — can be stale). Candidates = `[active_window] + windows`; map `{window.name: window}` (duplicate titles collapse); `extractOne(name, titles, score_cutoff=70)`; errors `"Application {name.title()} not found."`, `"No windows found on the desktop."`, `"Failed to get desktop state. Please try again."`. Then `bring_window_to_top(hwnd)` and poll `GetForegroundWindow()==hwnd` every 50 ms up to 1.0 s (`"Failed to bring {window.name} to the foreground within 1 second."`). Success: `"Restored {Title} from minimized and switched to it."` or `"Switched to {Title} window."` (`.title()` applied). **Failure raises ValueError** (tool error), unlike resize/launch.

`bring_window_to_top` (`desktop/service.py:586-661`): `IsWindow` check; `if IsIconic: ShowWindow(SW_RESTORE)`; fg=`GetForegroundWindow`; if fg invalid → `SetForegroundWindow; BringWindowToTop`. If fg thread == target thread or either 0 → same. Else `AllowSetForegroundWindow(ASFW_ANY=-1)`, `AttachThreadInput(current_tid, fg_tid, TRUE)` and `(current_tid, target_tid, TRUE)` (each failure, e.g. elevated target, ignored), `SetForegroundWindow`, `BringWindowToTop`, `SetWindowPos(hwnd, HWND_TOP, 0,0,0,0, SWP_NOMOVE|SWP_NOSIZE|SWP_SHOWWINDOW)`, detach in reverse. Exceptions logged, swallowed.

### 1.3 DisplayInventory
- Description: `Read active display layout and DPI metadata. Reports display index, device name, monitor/work-area bounds, resolution, orientation, primary flag, effective DPI, and scale.` RO=T I=T.
- Returns JSON array, one per display sorted by index:
```json
{"index":0,"device":"\\\\.\\DISPLAY1","primary":true,
 "bounds":{"left":0,"top":0,"right":2560,"bottom":1440,"width":2560,"height":1440},
 "work_area":{...same shape...},"resolution":"2560x1440",
 "orientation":"landscape","effective_dpi":144,"scale":1.5}
```
- `GetDisplays()` (`uia/core.py:751-828`): `EnumDisplayDevicesW(NULL,i)` → active index map for devices with `DISPLAY_DEVICE_ATTACHED_TO_DESKTOP(0x1)` (index = order among attached devices, keyed by upper-cased DeviceName); `EnumDisplayMonitors` → `GetMonitorInfoW(MONITORINFOEXW)` rcMonitor, rcWork, `primary = dwFlags & 1`, szDevice; index from map else lowest unused. DPI: `GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI=0)`, fallback `GetDpiForSystem`, fallback `GetDeviceCaps(LOGPIXELSX=88)`; `scale = round(dpi/96, 6)`. Orientation: `EnumDisplaySettingsW(dev, ENUM_CURRENT_SETTINGS=-1)` dmPelsWidth≥dmPelsHeight → `landscape` else `portrait` (fallback from rect).

### 1.4 PowerShell
- Description (exact): `Shell/command execution. Keywords: shell, run, execute, cmd, terminal, command line, script. A comprehensive system tool for executing any PowerShell commands. Use it to navigate the file system, manage files and processes, and execute system-level operations. Capable of accessing web content (e.g., via Invoke-WebRequest), interacting with network resources, and performing complex administrative tasks. This tool provides full access to the underlying operating system capabilities, making it the primary interface for system automation, scripting, and deep system interaction.` RO=F D=T I=F OW=T.
- Params: `command: str` (required), `timeout: int = 30` (seconds).
- Returns `"Response: {output}\nStatus Code: {returncode}"`.
- Executor (`powershell/service.py:173-232`):
  - Prefix `"$OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; "` + command, UTF-16LE → base64 → `-EncodedCommand`.
  - Shell: `pwsh` if on PATH else `powershell`; args `[shell, "-NoProfile", ("-OutputFormat","Text" only for powershell 5.1), "-EncodedCommand", b64]`.
  - cwd = `%USERPROFILE%`; stdin=DEVNULL; stdout/stderr piped; creationflags `CREATE_NEW_PROCESS_GROUP|CREATE_NO_WINDOW` (prevents console flash/focus steal).
  - Env `_prepare_env()`: copy of process env, **remove `PYTHONHOME`**, fill missing vars from `HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment` then `HKCU\Environment` (REG_SZ/REG_EXPAND_SZ, expanded); PATH = dedup(inherited; HKLM; HKCU) case-insensitive, trailing `\` ignored; PATHEXT from registry if inherited lacks `.EXE` (fallback `.COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC;.CPL;.PY;.PYW`); fill COMPUTERNAME (`GetComputerNameW`), USERNAME (`GetUserNameW`), USERPROFILE, HOMEDRIVE, HOMEPATH, USERDOMAIN(=COMPUTERNAME); set `NO_COLOR=1`.
  - Output: UTF-8 decode (errors=replace); **`output = stdout or stderr`** (stderr dropped when stdout non-empty). If rc≠0, `"Access is denied"` in output and not elevated (`IsUserAnAdmin`) append `"\n\nHINT: This command may require an elevated (Administrator) terminal. The Windows-MCP server is currently running at a lower integrity level."`.
  - Timeout: `CTRL_BREAK_EVENT` to group, wait 2.0 s grace, then `taskkill /PID <pid> /T /F`, wait 2.0 s; returns `("Command execution timed out", 1)`. Other exception → `"Command execution failed: {Type}: {e}", 1`.
- Internal callers (`Desktop.execute_command`, App, Registry, Notification) use default timeout **10 s**.
- Speed: each call spawns a fresh pwsh (300–1500 ms cold). Rust: keep a pre-spawned warm standby process (spawn the next one right after handing one out) to keep fresh-session semantics while hiding start-up; use Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` instead of taskkill for tree kill.

### 1.5 FileSystem
- Description (exact): `Manages file system operations with eight modes: 'read' (read text file contents with optional line offset/limit), 'write' (create or overwrite a file, set append=True to append), 'copy' (copy file or directory to destination), 'move' (move or rename file/directory), 'delete' (delete file or directory, set recursive=True for non-empty dirs), 'list' (list directory contents with optional pattern filter), 'search' (find files matching a glob pattern), 'info' (get file/directory metadata like size, dates, type). Relative paths are resolved from the user's Desktop folder. Use absolute paths to access other locations.` RO=F D=T.

| Param | Type | Default |
|---|---|---|
| mode | enum read,write,copy,move,delete,list,search,info | required |
| path | str | required |
| destination | str? | null |
| content | str? | null |
| pattern | str? | null |
| recursive, append, overwrite, show_hidden | bool\|str | false |
| offset, limit | int? | null |
| encoding | str | `utf-8` |

- Relative `path`/`destination` joined to `platformdirs.user_desktop_dir()` (FOLDERID_Desktop). All paths `Path.resolve()`.
- Constants: `MAX_READ_SIZE = 10*1024*1024`, `MAX_RESULTS = 500`.
- Exact outputs (`filesystem/service.py`, `views.py`):
  - read: not exists `Error: File not found: {p}`; not file `Error: Path is not a file: {p}`; > max `Error: File too large ({size:,} bytes). Maximum is 10,485,760 bytes. Use offset/limit parameters or the Shell tool for large files.` (checked even with offset/limit). Opened with `errors='replace'`. With offset/limit (1-based offset, default 1): `File: {p}\nLines {start+1}-{min(end,total)} of {total}:\n{content}`; else `File: {p}\n{content}`. Newlines: text mode (CRLF→LF).
  - write: mkdir parents; mode `a`/`w` in Python text mode, so on Windows every `\n` in content is written as `\r\n` (keep this for parity). Result `Written to {p} ({size:,} bytes)` / `Appended to ...`. Missing content → `Error: content parameter is required for write mode.`
  - copy: `Error: Source not found: {src}`; `Error: Destination already exists: {dst}. Set overwrite=True to replace.`; file → `copy2` (`Copied file: {src} -> {dst}`), dir → rmtree dst if overwrite, `copytree` (`Copied directory: ...`).
  - move: same checks, mkdir parent, remove dst if overwrite, `shutil.move` → `Moved: {src} -> {dst}`.
  - delete: `Error: Path not found: {t}`; file/symlink unlink `Deleted file: {t}`; dir non-empty & !recursive → `Error: Directory is not empty: {t}. Set recursive=True to delete non-empty directories.`; else `Deleted directory: {t}`.
  - list: recursive → `rglob(pattern or '*')`, else `iterdir` + `fnmatch(name, pattern)`; sorted dirs first then name lower; hidden = name starts with `.` (not FILE_ATTRIBUTE_HIDDEN); line format `  [DIR ] {rel}  ` / `  [FILE] {rel}  {size}`; header `Directory: {p}` + ` (filter: {pattern})`; >500 → `... (truncated, 500+ items)`; empty `Directory {p} is empty{ matching "pat"}.`
  - search: `rglob`/`glob`, sorted by name lower; header `Search: "{pattern}" in {root} ({n} matches)`; none → `No matches found for "{pattern}" in {root}`; truncation `... (truncated, 500+ matches)`.
  - info: lines `Path:`, `Type: Directory|File|Symlink|Other`, `Size: {fmt} ({n:,} bytes)`, `Created/Modified/Accessed: %Y-%m-%d %H:%M:%S`, `Read-only: True|False` (`os.access W_OK`), optional `Contents: {f} files, {d} directories`, `Extension: .ext|(none)`, `Link target:`.
  - `format_size`: `<1024 → "N B"`, KB/MB/GB with 1 decimal.
  - PermissionError → `Error: Permission denied: {p}` (+`\n\nHINT: This operation may require an elevated (Administrator) terminal.` when not elevated); other → `Error <verb>ing ...: {e}`.

### 1.6 Snapshot
- Description (exact, model depends on it): `Take a screenshot and inspect the screen. Keywords: screenshot, screen capture, see screen, observe, look, inspect, UI elements, what's on screen. Captures complete desktop state including: system language, focused/opened windows, interactive elements (buttons, text fields, links, menus with coordinates), and scrollable areas. Set use_vision=True to include screenshot with cursor highlight. Set use_annotation=False to get a clean screenshot without bounding box overlays on UI elements (default: True, draws colored rectangles around detected elements). Set use_ui_tree=False for a faster screenshot-only snapshot when you do not need interactive or scrollable element extraction. Set width_reference_lines/height_reference_lines to overlay a grid for better spatial reasoning (make sure vision is enabled to use it). Set use_dom=True for browser content to get web page elements instead of browser UI. Set display=[0] or display=[0,1] using zero-based active Windows display indices; omit it to keep the default full-desktop behavior. Set region=[left, top, right, bottom] in virtual-desktop pixel coordinates to capture and inspect only that rectangle instead of the whole screen/display — useful when you already know which area matters and want to save tokens; region takes precedence over display when both are given, and an invalid or out-of-bounds region raises an error rather than silently capturing something else. Always call this first to understand the current desktop state before taking actions.` RO=T I=T.

| Param | Type | Default |
|---|---|---|
| use_vision | bool\|str | false |
| use_dom | bool\|str | false |
| use_annotation | bool\|str | true |
| use_ui_tree | bool\|str | true |
| width_reference_line | int? | null (note: singular, description says plural) |
| height_reference_line | int? | null |
| display | int[]? | null |
| region | int[4] \| JSON string? | null |

- Errors are **returned as text**, not raised: `['Error capturing desktop state: {e}. Please try again.']`.
- `use_dom && !use_ui_tree` → ValueError `use_dom=True requires use_ui_tree=True`.
- Grid only if both reference lines truthy (and, in practice, only when `use_annotation` is true — see §3.4).
- Pipeline and output in §2–§4.

### 1.7 Screenshot
- Description (exact): `Captures a fast screenshot-first desktop snapshot with cursor position, desktop/window summaries, and an image. This path skips UI tree extraction for speed. Use Snapshot when you need interactive element ids, scrollable regions, or browser DOM extraction. Set display=[0] or display=[0,1] using zero-based active Windows display indices to capture only those monitors. Set region=[left, top, right, bottom] in virtual-desktop pixel coordinates to capture only that rectangle instead of the whole screen/display — useful when you already know which area matters and want to save tokens; region takes precedence over display when both are given, and an invalid or out-of-bounds region raises an error rather than silently capturing something else. Note: the returned image may be downscaled for efficiency; when it is, multiply image coordinates by the ratio of original size to displayed size to get the actual screen coordinates for mouse actions (Click, Move, etc.).` RO=T I=T.
- Params: `use_annotation: bool|str = false`, `width_reference_line: int? `, `height_reference_line: int?`, `display: int[]?`, `region: int[4]|str?`.
- = `get_state(use_vision=True, use_dom=False, use_ui_tree=False, ...)`; response uses `include_ui_details=False` and adds metadata line `UI Tree: Skipped for fast screenshot-only capture. Call Snapshot when you need interactive or scrollable elements.`
- Fast path skips window enumeration entirely (`windows=[]`, `active_window=None`) → text shows `No active window found` / `No windows found`. Error text: `Error capturing screenshot: {e}. Please try again.`
- **Side effect**: overwrites `desktop.desktop_state` with an empty tree → subsequent `label=` calls fail with `Label N out of range` until next Snapshot.

### 1.8 Click
- Description (exact): `Performs mouse clicks at specified coordinates [x, y] or passing a UI element's label/id. Supports button types: 'left' for selection/activation, 'right' for context menus, 'middle'. Supports clicks: 0=hover only (no click), 1=single click (select/focus), 2=double click (open/activate). Provide either loc or label.` RO=F D=T.
- Params: `loc: int[2]|str?`, `label: int?`, `button: enum left|right|middle = left`, `clicks: int = 1`. label wins over loc.
- Errors: `Either loc or label must be provided.`; `Location must be a list of exactly 2 integers [x, y]`; label path: `Desktop state is empty. Please call Snapshot first.` / `Failed to find element with label {label}: {e}`; bounds: `Coordinates ({x},{y}) are outside the desktop bounds x={left}..{right}, y={top}..{bottom}` (virtual screen `SM_X/Y/CX/CYVIRTUALSCREEN`, right=left+w-1).
- Behaviour (`desktop/service.py:722-755`): clicks=0 → `SetCursorPos` only. left & clicks≥2 → loop `clicks` times `Click(x,y,waitTime = GetDoubleClickTime()/2000 s between, 0.5 s after last)`; left & clicks<2 (incl. negative) → single `Click(x,y)` (waitTime 0.5 s). right/middle → `clicks` times `RightClick/MiddleClick` (each 0.5 s wait).
- `uia.Click` (`uia/core.py:280`): `SetCursorPos(x,y)`; `mouse_event(LEFTDOWN|MOVE|ABSOLUTE|VIRTUALDESK, nx, ny)`; sleep 50 ms; `mouse_event(LEFTUP|MOVE|ABSOLUTE|VIRTUALDESK)`; sleep waitTime. Normalisation: `nx = round((x-vleft)*65535/max(vw-1,1))`, `ny = round((y-vtop)*65535/max(vh-1,1))` (patch: MOVE flag required, else coords ignored; VIRTUALDESK for multi-monitor).
- Returns `"{Hover|Single|Double} {button} clicked at ({x},{y})."` (clicks>2 → `"None left clicked..."`).
- Python latency: single ≈ 550 ms, double ≈ 850 ms. Rust target: one `SendInput` batch (move+down+up), ≤ 2–5 ms; for double click keep down→down interval < `GetDoubleClickTime()` and inside `SM_CXDOUBLECLK` rect (no artificial 250 ms).

### 1.9 Type
- Description (exact): `Types text at specified coordinates [x, y] or passing a UI element's label/id. Set clear=True to clear existing text first, False to append. Set press_enter=True to submit after typing. Set caret_position to 'start' (beginning), 'end' (end), or 'idle' (default). Provide either loc or label. clear and press_enter accept only true or false. An empty text types nothing, so combine it with clear=True to just empty a field.`
- Params: `text: str` (required), `loc`, `label`, `clear: bool|str=false` (strict), `caret_position: enum start|idle|end = idle`, `press_enter: bool|str=false` (strict).
- Sequence (`desktop/service.py:767-814`): validate point → `Click(x,y)` (550 ms) → caret: `SendKeys("{Home}"|"{End}", waitTime=0.05)` → if clear: `sleep(0.5)`, `SendKeys("{Ctrl}a",0.05)`, `SendKeys("{Back}",0.05)` → text: if `len(text) >= 20` and no `\n \t { }` → **clipboard paste** (`GetClipboardText` save, `SetClipboardText(text)`, sleep 50 ms, `SendKeys("{Ctrl}v",0.05)`, restore prior only if clipboard still equals `text`); else per character `SendKeys(escape(ch), interval=0.04, waitTime=0.05)` (escape: `{`→`{{}`, `}`→`{}}`, `\n`→`{Enter}`, `\t`→`{Tab}`, `\r` dropped) → press_enter `SendKeys("{Enter}",0.05)`.
- Unicode chars sent as `SendInput KEYEVENTF_UNICODE` down/up (astral chars: one pair per UTF-16 unit — patch).
- Patch rationale: per-key typing loses keys on loaded VMs ("hello tttt…"), hence paste threshold 20 and 40 ms interval.
- Returns `"Typed {text} at ({x},{y})."`.
- Rust: one `SendInput` array of KEYEVENTF_UNICODE events (all chars) is atomic w.r.t. other input and does not lose keys; paste only as an option for very long text. Keep the clipboard-restore guard.

### 1.10 Scroll
- Description (exact): `Scrolls at coordinates [x, y], a UI element's label/id, or current mouse position if loc=None. Type: vertical (default) or horizontal. Direction: up/down for vertical, left/right for horizontal. wheel_times controls amount (1 wheel ≈ 3-5 lines). Use for navigating long content, lists, and web pages.` RO=F D=F I=T.
- Params: `loc`, `label`, `type: enum horizontal|vertical = vertical`, `direction: enum up|down|left|right = down`, `wheel_times: int = 1`.
- If loc: smooth `move(loc)` first (no bounds validation). Vertical: per notch `mouse_event(WHEEL, 0,0, ±120)` + 50 ms + 500 ms (`WheelUp/Down(1)` defaults). Horizontal: holds Shift (`PressKey(VK_SHIFT, 0.05)` via ledger `"key:shift"`) and sends vertical wheel (left = WheelUp, right = WheelDown) — not `MOUSEEVENTF_HWHEEL`.
- Wrong direction for type returns text `Invalid direction. Use "up" or "down".` / `Invalid direction. Use "left" or "right".`
- Returns `"Scrolled {type} {direction} by {wheel_times} wheel times at ({x},{y})."`; **when loc is None returns empty string** (operator-precedence bug).
- Python: ~550 ms per notch. Rust: batch N wheel events (or one event with `mouseData = ±120*N` — note some apps clamp; prefer N events in one `SendInput`), use `MOUSEEVENTF_HWHEEL` for horizontal with Shift fallback option.

### 1.11 Move
- Description (exact): `Moves mouse cursor to coordinates [x, y] or passing a UI element's label/id. Set drag=True to perform a drag-and-drop operation from the current mouse position to the target coordinates, or provide from_loc=[x, y] to make the drag explicit-start and atomic in one tool call. Optional duration controls bounded intermediate movement. Default (drag=False) is a simple cursor move (hover). Provide either loc or label.`
- Params: `loc`, `label`, `drag: bool|str=false` (strict), `from_loc: int[2]|str?`, `duration: float|int|str?`.
- Errors: `loc must be a list of exactly 2 integers [x, y]`, `from_loc must be a list of exactly 2 integers [x, y]`, `from_loc and duration require drag=True`; drag points strictly parsed: ints or strings matching `^[+-]?\d+$`, booleans rejected (`... must contain integers, not booleans`); duration: finite, 0..10 s (`duration must be between 0 and 10 seconds`, `duration must be a finite number of seconds`).
- move (`desktop/service.py:976-986`): `steps = max(1, min(80, max(|dx|,|dy|)//20))`; each step `SetCursorPos(cx+dx*i//steps, cy+dy*i//steps)` + sleep 3 ms. Returns `"Moved the mouse pointer to ({x},{y})."`.
- drag (`desktop/service.py:930-974`): **sleep 0.5 s first**; start = from_loc or `GetCursorPos`; ledger `"mouse:left"` press = `PressMouse(cx,cy, waitTime=0.05)`; steps = no duration → `max(1,min(80, dist//20))` at 10 ms; duration → `max(1, min(200, ceil(d/0.01)))` at `d/steps`; `SetCursorPos(cx+round(dx*i/steps), ...)`; release `ReleaseMouse(0.05)`. Returns `"Dragged from ({sx},{sy}) to ({x},{y})."` or `"... over {d:.3f} seconds."`.
- Note: SetCursorPos-based drag produces no `WM_MOUSEMOVE` with button flags in some apps; Rust should send `MOUSEEVENTF_MOVE|ABSOLUTE|VIRTUALDESK` events during drag.

### 1.12 Shortcut
- Description (exact): `Executes keyboard shortcuts using key combinations separated by +. Examples: "ctrl+c" (copy), "ctrl+v" (paste), "alt+tab" (switch apps), "win+r" (Run dialog), "win" (Start menu), "ctrl+shift+esc" (Task Manager). Use for quick actions and system commands.` RO=F D=T.
- Param `shortcut: str`. Split on `+`, strip each; 1-char key → literal char; else alias map `{"backspace":"Back","capslock":"Capital","scrolllock":"Scroll","windows":"Win","command":"Win","option":"Alt"}` then `"{Name}"`. `SendKeys(str, interval=0.01)` (waitTime default **0.5 s**). Returns `"Pressed {shortcut}."`. (`ctrl++` impossible; unknown names → ValueError from parser.)
- SendKeys semantics needed for parity: special names (case-insensitive) from `SpecialKeyNames` (LBUTTON … ATTN incl. ENTER/RETURN, ESC/ESCAPE, PAGEUP/PRIOR, PAGEDOWN/NEXT, DEL/DELETE, INS/INSERT, PRINTSCREEN/SNAPSHOT, WIN/LWIN/RWIN, APPS, F1–F24, NUMPAD0–9, MULTIPLY/ADD/SUBTRACT/DECIMAL/DIVIDE, LSHIFT/RSHIFT/LCTRL/RCTRL/LALT/RALT, BROWSER_*, VOLUME_*, MEDIA_*, LAUNCH_*, OEM_1..OEM_102). Hold keys = WIN, LWIN, RWIN, SHIFT, LSHIFT, RSHIFT, CTRL, CONTROL, LCTRL, RCTRL, LCONTROL, ALT, LALT, RALT: a hold key stays down until the next non-hold key is pressed; then all are released in reverse. Within a hold, chars in `CharacterCodes` (`0-9 a-z A-Z ` - = [ ] \ ; ' , . /`) are sent as VK codes; others as Unicode. All VK events use `keybd_event(vk, MapVK scan, flags|KEYEVENTF_EXTENDEDKEY)` — **ExtendedKey set on every VK** (quirk); hotkey gaps 10 ms.
- Rust: build one `SendInput` batch: modifiers down (in order), key down/up, modifiers up (reverse); set EXTENDEDKEY only for genuinely extended keys; total ≤ 1 ms.

### 1.13 Wait
- Description (exact): `Pauses execution for specified duration in seconds. Use when waiting for: applications to launch/load, UI animations to complete, page content to render, dialogs to appear, or between rapid actions. Helps ensure UI is ready before next interaction.` RO=T I=T.
- `duration: int` → `time.sleep(duration)` → `"Waited for {duration} seconds."` (holds the global tool lock; not interruptible by takeover).

### 1.14 WaitFor
- Description (exact): `Waits until a UI condition is satisfied, polling the Windows accessibility tree inside the tool to avoid repeated Snapshot calls. Conditions: text_exists, active_window, element_exists, element_enabled, focused_element. Provide text and/or window_name depending on the condition. Set use_dom=True for browser DOM text.` RO=T I=T.
- Params: `condition: str` (required), `text: str?`, `window_name: str?`, `timeout: float = 10.0` (0<t≤120), `interval: float = 0.25` (0<i≤5), `use_dom: bool|str = false` (strict).
- Normalisation: `strip().lower().replace("-","_")`, aliases `text→text_exists, window→active_window, element→element_exists, enabled→element_enabled, focused→focused_element`. Errors: `condition must be one of: text_exists, active_window, element_exists, element_enabled, focused_element`; `timeout must be greater than 0 and at most 120 seconds`; `interval must be greater than 0 and at most 5 seconds`; `text is required when condition is text_exists`; `text or window_name is required when condition is active_window`; `text or window_name is required when condition is element_exists or element_enabled`; `timeout must be a finite number` (bool rejected).
- Loop: each attempt = **full** `desktop.get_state(use_vision=False, use_dom, use_ui_tree=True, use_annotation=False)` (also overwrites `desktop_state`). Matching (all case-insensitive `casefold` substring; `None` expected = match):
  - text_exists: sources = active window name, all window names, every interactive+scrollable node's name, control_type, window_name, every metadata value, every DOM informative text. Detail `text 'X' appeared` / `text 'X' was absent`.
  - active_window: expected = window_name or text vs active window name. `active window matched 'N'` / `active window was 'N'`.
  - element_exists / element_enabled (**identical — enabled not checked**; tree only contains enabled elements anyway): node where (name or control_type or any metadata value matches text) and window_name matches. `element matched 'N'` / `matching element was absent`.
  - focused_element: same plus `metadata.has_focused`. `focused element matched 'N'` / `matching focused element was absent`.
- Success: `"WaitFor condition '{c}' satisfied after {elapsed:.2f}s and {n} attempt(s): {detail}."`; timeout raises `TimeoutError("Timed out after {timeout:.2f}s waiting for '{c}': {detail}.")`. Sleep `min(interval, remaining)`.
- Rust: active_window via `GetForegroundWindow`+`GetWindowTextW` (µs); element/text via cached subtree query or UIA events (`FocusChanged`, `StructureChanged`, `Window_WindowOpened`) instead of whole-desktop rebuilds.

### 1.15 Scrape
- Description (exact): `Fetch/scrape web page content from a URL. Keywords: scrape, fetch, browse, web, URL, extract, download, read webpage. By default (use_dom=False), performs a lightweight HTTP request to the URL and returns a clean LLM-processed summary of the page to avoid context bloat. Provide query to focus extraction on specific information. Set use_dom=True to extract from the active browser tab's DOM instead (required when site blocks HTTP requests; supported in Chrome, Edge, and Firefox). Set use_sampling=False to get raw content without LLM processing.` RO=T I=T OW=T.
- Params: `url: str`, `query: str?`, `use_dom: bool|str=false`, `use_sampling: bool|str=true`. Async tool.
- HTTP path (`desktop/service.py:1033-1052`): up to 5 hops of `safe_get(url, timeout=10)` (no auto-redirect; each hop re-validated: scheme http/https only, no userinfo, DNS-resolve and reject private/loopback/link-local/multicast/reserved/unspecified; connection pinned to the validated IP), `Location` joined with `urljoin`; 6th → `Too many redirects while fetching URL`; `raise_for_status`; `markdownify(html)`. Errors: `HTTP error for {url}: {e}`, `Failed to connect to {url}: {e}`, `Request timed out for {url}: {e}`.
- DOM path: `get_state(use_vision=False, use_dom=True)` on UIA thread; no `dom_node` → `No DOM information found. Please open {url} in browser first.`; content = `"\n".join(dom_informative_nodes.text)` wrapped as `"{Reached top|Scroll up to see more}\n{content}\n{Reached bottom|Scroll down to see more}"` (from `vertical_scroll_percent` ≤0 / ≥100). URL is not checked against the tab.
- Sampling: `ctx.sample(messages="Raw scraped content from {url}:\n\n{content}", system_prompt="You are a web content extractor. Given raw webpage content, extract and present only the meaningful information in clean, concise prose or structured format. Strip out navigation menus, cookie banners, ads, footer links, and all other boilerplate. Preserve important data, facts, and structure.{ Focus specifically on: {query}.}", max_tokens=2048)` → `"URL: {url}\nContent:\n{result.text}"`; any exception (client without sampling) → raw `"URL: {url}\nContent:\n{content}"`.

### 1.16 MultiSelect
- Description (exact): `Selects multiple items such as files, folders, or checkboxes if press_ctrl=True, or performs multiple clicks if False. Pass locs (list of coordinates) or labels (list of UI element labels/ids).`
- Params: `locs: int[][]|str?`, `labels: int[]|str?`, `press_ctrl: bool|str = true` (loose). Labels resolved and **appended after** locs. Errors: `Either locs or labels must be provided.`, `Desktop state is empty. Please call Snapshot first.`, `Failed to resolve labels {labels}: {e}`.
- Hold Ctrl via ledger `"key:ctrl"` (`PressKey(VK_CONTROL,0.05)`); per loc `Click(x,y,waitTime=0.2)` + `sleep(0.5)` (≈750 ms each); no bounds validation. Returns `"Multi-selected elements at:\n(x,y)\n(x,y)..."`.

### 1.17 MultiEdit
- Description (exact): `Enters text into multiple input fields at specified coordinates locs=[[x,y,text], ...] or using labels=[[label,text], ...]. Provide either locs or labels.`
- Params: `locs: list[list]|str?`, `labels: list[list]|str?`. Label items must be length 2 (`Each label item must be [label, text]. Invalid: {item}`), `int(item[0])` (`Invalid label id in item: {item}`), wrapped `Failed to process labels: {e}`.
- Each entry → `type((x,y), text, clear=True)` (caret idle, no enter). Returns `"Multi-edited elements at: (x,y) with text 'T', (x,y) with text 'T'"`.

### 1.18 Clipboard
- Description (exact): `Copy/paste clipboard operations. Keywords: copy, paste, cut, clipboard, text transfer. Use mode="get" to read current clipboard content, mode="set" to set clipboard text.` RO=F D=F I=T.
- Params: `mode: enum get|set`, `text: str?`. pywin32 `OpenClipboard()` (no retry when locked by another app → exception).
- get: `CF_UNICODETEXT` available → `"Clipboard content:\n{data}"`, else `"Clipboard is empty or contains non-text data."`. set: missing → `"Error: text parameter required for set mode."`; `EmptyClipboard; SetClipboardText(text, CF_UNICODETEXT)` → `"Clipboard set to: {text[:100]}{'...' if len>100}"`.
- Rust: retry `OpenClipboard(hwnd)` ~10× at 5 ms.

### 1.19 Process
- Description (exact): `List and kill running processes. Keywords: task manager, running tasks, kill, terminate, stop process, PID, CPU, memory usage. Use mode="list" to list running processes with filtering and sorting options. Use mode="kill" to terminate processes by PID or name.`
- Params: `mode: enum list|kill`, `name: str?`, `pid: int?`, `sort_by: enum memory|cpu|name = memory`, `limit: int = 20`, `force: bool|str = false`.
- list: `psutil.process_iter(["pid","name","cpu_percent","memory_info"])`; mem = RSS MB (1 decimal); **cpu_percent is always 0.0** (first psutil sample) — bug; name filter `thefuzz.fuzz.partial_ratio(name.lower(), pname.lower()) > 60`; sort desc for memory/cpu, asc for name; `[:limit]`. Output `"Processes ({n} shown):\n" + tabulate(headers ["PID","Name","CPU%","Memory"], rows [pid, name, "x.x%", "x.x MB"], tablefmt="simple")`; none → `No processes found{ matching X}.`
- kill: neither → `Error: Provide either pid or name parameter for kill mode.`; pid: `terminate()` (= `TerminateProcess`, same as kill on Windows) / `kill()`; `No process with PID {pid} found.`, `Access denied to kill PID {pid}. Try running as administrator.`; name: exact case-insensitive match of image name, all matches; none → `No process matching "{name}" found or access denied.`; ok → `"{Force killed|Terminated}: a.exe (PID 1), ..."`.
- Rust: `CreateToolhelp32Snapshot`/`NtQuerySystemInformation(SystemProcessInformation)` gives names, WorkingSetSize and CPU times in one syscall; compute CPU% from a cached previous sample or a 100–200 ms double sample.

### 1.20 Notification
- Description: `Sends a Windows toast notification with a title and message.` Params (all required): `title` ("The title/heading of the toast notification."), `message` ("The body text of the toast notification displayed below the title."), `app_id` ("The valid Application User Model ID of the toast notification. Required to display the notification in a specific app.").
- Runs **Windows PowerShell 5.1** (`shell="powershell"`, WinRT not in pwsh) script: loads `Windows.UI.Notifications.ToastNotificationManager` and `Windows.Data.Xml.Dom.XmlDocument`, here-string `<toast><visual><binding template="ToastGeneric"><text>$notifTitle</text><text>$notifMessage</text></binding></visual></toast>` (title/message XML-escaped then PS single-quoted), `CreateToastNotifier($appId).Show($toast)`.
- Returns `Notification sent: "{title}" - {message}` or `Notification may have been sent. PowerShell output: {response[:200]}`.
- Rust: `windows::UI::Notifications::ToastNotificationManager::CreateToastNotifierWithId(app_id)` + `XmlDocument::LoadXml` directly (~5 ms vs ~1 s).

### 1.21 Registry
- Description (exact): `Read and write the Windows Registry. Keywords: regedit, registry key, HKEY, HKCU, HKLM, Windows settings, registry value. Use mode="get" to read a value, mode="set" to create/update a value, mode="delete" to remove a value or key, mode="list" to list values and sub-keys under a path. Paths use PowerShell format (e.g. "HKCU:\\Software\\MyApp", "HKLM:\\SOFTWARE\\Microsoft\\Windows\\CurrentVersion").`
- Params: `mode: enum get|set|delete|list`, `path: str`, `name: str?`, `value: str?`, `type: enum String|ExpandString|Binary|DWord|MultiString|QWord = String`.
- All via PowerShell (10 s timeout), PS single-quote escaping (`'`→`''`):
  - get: `Get-ItemProperty -Path '<p>' -Name '<n>' | Select-Object -ExpandProperty '<n>'` → `Registry value [{path}] "{name}" = {out.strip()}`; error `Error reading registry: {out}`; missing name `Error: name parameter is required for get mode.`
  - set: `if (-not (Test-Path P)) { New-Item -Path P -Force | Out-Null }; Set-ItemProperty -Path P -Name N -Value V -Type T -Force` → `Registry value [{path}] "{name}" set to "{value}" (type: {T}).`; errors `Error writing registry: ...`, `Error: value parameter is required for set mode.`, invalid type `Error: invalid registry type 'X'. Allowed: Binary, DWord, ExpandString, MultiString, QWord, String`.
  - delete: with name `Remove-ItemProperty -Path P -Name N -Force` → `Registry value [{path}] "{name}" deleted.`; without name `Remove-Item -Path P -Recurse -Force` → `Registry key [{path}] deleted.`
  - list: values `Get-ItemProperty ... | Select-Object * -ExcludeProperty PS* | Format-List | Out-String` + subkeys `Get-ChildItem | PSChildName` → `Registry key [{path}]:\nValues:\n<Name : value lines>\n\nSub-Keys:\n<names>` or `No values or sub-keys found.`
- Rust: native `RegOpenKeyExW/RegGetValueW/RegSetKeyValueW/RegDeleteKeyValueW/RegDeleteTreeW/RegEnumValueW/RegEnumKeyExW`; map `HKCU:`/`HKLM:`/`HKCR:`/`HKU:`/`HKCC:` and `Registry::HKEY_*` prefixes; Value parsing like PS: DWord/QWord decimal (or 0x hex), Binary = comma/space separated bytes, MultiString = PS splits? (PS passes single string → one element). Emulate the `Format-List` style `Name : Value` (names padded to the longest name).

---

## 2. Desktop.get_state pipeline (Snapshot / WaitFor / Scrape-DOM / App resize)

Order (`desktop/service.py:87-315`):

1. Bool coercion; `use_dom && !use_ui_tree` → ValueError.
2. `displays = GetDisplays()`; `available_displays = [Display(index, device_name, bbox, primary)]`.
3. `region_rect = parse_region_selection(region)`: must be list/tuple len 4 of non-bool ints (`region must be a JSON array of 4 integers [left, top, right, bottom]`, `region must contain only integers [left, top, right, bottom]`, `region must satisfy right > left and bottom > top`); must overlap virtual screen (`region {region} does not overlap the virtual screen bounds ({l},{t},{r},{b})`). The region is **not clipped** to the screen (capture of off-screen part depends on backend).
4. `display_indices = parse_display_selection(display)`: None/"" → None; bool → error `display must be a JSON array of zero-based active display indices, for example [0] or [0,1]`; int → [int]; list of ints ≥0 deduped preserving order (`display must contain only zero-based active display indices`). Invalid index → `Invalid display index {i}. Available displays: 0,1`; no monitors → `No displays detected`.
5. `capture_rect = region_rect or union(rect of selected displays) or None` (None = full virtual desktop). `screenshot_region = bbox(capture_rect)`.
6. If `use_ui_tree`: `controls_handles = get_controls_handles()`, `windows, windows_handles = get_windows(controls_handles)`, `active_window = get_active_window(windows)` (§2.1). Else all empty/None (fast path: avoids hangs from not-responding launching apps).
7. `cursor_position = GetCursorPos()` (tuple `(x, y)`).
8. Virtual desktops: `get_current_desktop()` and `get_all_desktops()` (§6); `RuntimeError` → `{"id":"00000000-0000-0000-0000-000000000000","name":"Default Desktop"}`.
9. Remove active window from `windows`.
10. Tree (if use_ui_tree): `other = controls_handles - windows_handles - {active}`; if region: active kept only if it intersects region, and **every app window intersecting the region is added to `other`**. `tree.get_state(active_or_None, list(other), use_dom)` (§3). Else synthetic root `TreeElementNode(name="Desktop", control_type="PaneControl", bbox=region or screen_box)`.
11. Region filtering (if region): clip active window/windows bboxes (drop if no overlap), clip every interactive/scrollable/dom node (drop if none) and **recompute center of the clipped box**; semantic tree recursively clipped (non-desktop node without box and without kept children dropped); root bbox = region; cursor set to None if outside `[left,right) × [top,bottom)`.
12. Screenshot (if use_vision): annotated (`use_annotation`) or plain capture (§4); `original_size`; scale = `min(env scale, 1920/w if w>1920, 1080/h if h>1080)`; if ≠1.0 `resize((int(w*s), int(h*s)), LANCZOS)`.
13. Store `self.desktop_state = DesktopState(...)` (**always overwritten** — the label map lives here).

### 2.1 Window discovery

`get_controls_handles()` (`desktop/service.py:1068-1093`): `EnumWindows` keep `IsWindow && IsWindowVisible && IVirtualDesktopManager::IsWindowOnCurrentVirtualDesktop(hwnd)` (COM call per window; failure → True), plus `FindWindow("Progman")`, `FindWindow("Shell_TrayWnd")`, `FindWindow("Shell_SecondaryTrayWnd")` (only first secondary taskbar). Returned as a **set** (unordered).

`get_windows(handles)` (`desktop/service.py:1180-1233`), per hwnd (enumerate index = `depth`, meaningless set order — not z-order):
- `ControlFromHandle(hwnd)` (`IUIAutomation::ElementFromHandle` + `CurrentControlType`).
- `is_overlay_window`: `"Overlay" in Name.strip()` → skip; or empty name **and** `len(GetChildren())==0` → skip (patch: name-only check broke ARM64/x86-emulated Python where children enumeration degrades).
- Must be `WindowControl` or `PaneControl`; must support WindowPattern with `CanMinimize && CanMaximize`.
- Status: `IsIconic` → Minimized, `IsZoomed` → Maximized, `IsWindowVisible` → Normal, else Hidden.
- Skip if `BoundingRectangle` empty and not minimized.
- `Window(name=Name, depth, status, bbox, handle=NativeWindowHandle, process_id=ProcessId, is_browser)`; `is_browser = psutil.Process(pid).name().lower() ∈ {"chrome.exe","msedge.exe","firefox.exe"}`.
- Any exception → whole list empty.

`get_active_window(windows)` (`desktop/service.py:1100-1160`): up to **3 attempts, 100 ms sleep** on NULL foreground or exception (patch for focus transitions). `GetForegroundWindow` → `ControlFromHandle` → walk `GetParentControl()` until parent is root (`GetRootControl().NativeWindowHandle`) → top-level control. ClassName `Progman` → None. If handle in `windows` return that object, else build a Window ad hoc (depth 0).

Rust (big win, all Win32, sub-ms): `EnumWindows` + `IsWindowVisible` + `DwmGetWindowAttribute(DWMWA_CLOAKED)` (cloaked ≈ other desktop / suspended UWP) or keep `IsWindowOnCurrentVirtualDesktop`; title `GetWindowTextW`; style `WS_MINIMIZEBOX|WS_MAXIMIZEBOX` as CanMinimize/CanMaximize proxy (verify parity for UWP `ApplicationFrameWindow` and Chromium windows; fall back to UIA WindowPattern only for windows whose style lacks both); rect `GetWindowRect` (UIA BoundingRectangle ≈ GetWindowRect incl. invisible resize borders; DWM extended frame bounds would differ — keep GetWindowRect for parity); pid `GetWindowThreadProcessId`; process name `QueryFullProcessImageNameW` (cache per pid); active top-level `GetAncestor(GetForegroundWindow(), GA_ROOT)`. Real z-order is available for free from `EnumWindows` order — consider emitting it as Depth.

### 2.2 Labels → coordinates

- `label` = index into `desktop_state.tree_state.interactive_nodes`; `label ≥ len(interactive)` → index into `scrollable_nodes` (`label - len(interactive)`); else `IndexError("Label {label} out of range")`. Returns node **center** `(x,y)` (`desktop/service.py:663-697`).
- Interactive node order: active window first, then other handles in set order; within a window the traversal visits children **right-to-left** (`reversed(children)`) for native apps and left-to-right inside DOM; word nodes appended right after their owner.
- The textual UI Tree shows coordinates, **not label numbers**; label numbers are only visible as the annotation numbers drawn on the screenshot (index i of `interactive_nodes`, scrollables never drawn). Rust may expose ids explicitly (e.g. `#12`) — recommended.
- State staleness: any later `get_state` (Screenshot, WaitFor, App resize-by-name, Scrape DOM) replaces the map.

---

## 3. Accessibility tree (tree/service.py)

### 3.1 Constants
- `INTERACTIVE_CONTROL_TYPE_NAMES` = Button, ListItem, MenuItem, Edit, CheckBox, RadioButton, ComboBox, Hyperlink, SplitButton, TabItem, TreeItem, DataItem, HeaderItem, TextBox(nonexistent), Spinner, **Slider** (patch: was missing, Settings "Text size" slider never appeared), ScrollBar (all `*Control`).
- `INTERACTIVE_ROLES` (MSAA role names via `AccessibleRoleNames[LegacyIAccessible.Role]`): PushButton, SplitButton, ButtonDropDown, ButtonMenu, ButtonDropDownGrid, OutlineButton, Link, Text, IpAddress, HotkeyField, ComboBox, DropList, CheckButton, RadioButton, MenuItem, ListItem, PageTab, OutlineItem, Slider, SpinButton, Dial, ScrollBar, Grip, ColumnHeader, RowHeader, Cell.
- `DOCUMENT_CONTROL_TYPE_NAMES` = {DocumentControl}; `STRUCTURAL_CONTROL_TYPE_NAMES` = Pane, Group, Custom, ToolBar, Tab, MenuBar; `INFORMATIVE_CONTROL_TYPE_NAMES` = Text, Image, StatusBar.
- `DEFAULT_ACTIONS` = Click, Press, Jump, Check, Uncheck, Double Click. `THREAD_MAX_RETRIES = 3`.
- Element budget: `WINDOWS_MCP_MAX_TREE_ELEMENTS` (default **500**, invalid/<1 → 500); fresh per capture; `try_consume()` per appended interactive/scrollable/word/DOM-text node; traversal stops descending (and skips remaining windows) once exhausted; `truncated` flag.
- `WINDOWS_MCP_EXCLUDE_PROCESSES` = comma list of process basenames (casefold); resolved via `GetWindowThreadProcessId`+psutil **before any UIA call** (so a hung provider is never entered).

### 3.2 Per window (`get_window_wise_nodes`, `get_nodes`)
- Windows processed **sequentially** on the UIA thread (comment: STA deadlock avoidance).
- Pre-pass per handle: exclusion check; `ControlFromHandle`; if an active window exists, skip `Progman` (desktop icons only appear when nothing is focused); `is_browser`.
- Retry: attempts 0..3, sleep before attempt a≥1 = `0.5 * 2^(a-1)` s (0.5, 1, 2); final failure → `failed_handles` (TreeState.status=False). Dead elements (`UIA_E_ELEMENTNOTAVAILABLE` etc.) are pruned silently.
- `get_nodes`: two CacheRequests from `create_tree_traversal_cache()` — element scope (`TreeScope_Element`) and children scope; `window_bounding_box = node.BoundingRectangle` (live); `window_name = Name.strip()` corrected: `Progman`→`Desktop`, `Shell_TrayWnd|Shell_SecondaryTrayWnd`→`Taskbar`, `Microsoft.UI.Content.PopupWindowSiteBridge`→`Context Menu` (matches the *name*, not class).
- Semantic window node only for non-browser windows; browsers get a post-hoc flat window node built from DOM interactive + DOM text nodes ⇒ **browser chrome (tabs, address bar) is in `interactive_nodes` but absent from the textual UI Tree** (parity bug; consider fixing).
- `use_dom=True`: browsers return only DOM nodes (+ scrollables); non-browser windows return nothing.
- `use_dom=False`: `interactive_nodes += dom_interactive_nodes`.
- Firefox: if browser && use_dom && no `RootWebArea` found → IA2/MSAA walk (§3.6).

### 3.3 CacheRequest (tree/cache_utils.py)
Properties: Name, AutomationId, LocalizedControlType, AcceleratorKey, ClassName, ControlType, RuntimeId, IsContentElement, FrameworkId, ClickablePoint, IsEnabled, IsOffscreen, IsControlElement, HasKeyboardFocus, IsKeyboardFocusable, IsPassword, BoundingRectangle, HelpText, LegacyIAccessible{Role,Value,DefaultAction,State}, Scroll{HorizontallyScrollable,VerticallyScrollable,HorizontalScrollPercent,VerticalScrollPercent}, ExpandCollapseState, Selection{CanSelectMultiple,IsSelectionRequired,Selection}, SelectionItem{IsSelected,SelectionContainer}, Window.IsModal, Toggle.ToggleState, RangeValue{Value,Minimum,Maximum}. Patterns: LegacyIAccessible, Scroll, Window. Default TreeFilter (ControlView), AutomationElementMode Full.

Traversal cost model: root `BuildUpdatedCache(Element)` once; then **one `BuildUpdatedCache(TreeScope_Children)` cross-process call per visited node** (`get_cached_children`), fallback to live `GetChildren` on failure. Plus live (uncached) calls listed in §3.5.

Rust fast path: one `IUIAutomationElement::BuildUpdatedCache` / `FindAllBuildCache` with `TreeScope_Subtree` per top-level window (single round trip, provider-side walk) using the same property list, `AutomationElementMode_None` (no live references needed except for TextPattern/word work), then walk the cached tree in-process with `GetCachedChildren`. Guard with `IUIAutomation2::put_TransactionTimeout`/`ConnectionTimeout` (~1–2 s) and `WINDOWS_MCP_MAX_TREE_ELEMENTS`; for huge lists fall back to per-level caching to honour the budget. Do multiple windows in parallel on MTA threads. Cycle detection by RuntimeId still needed if walking live.

### 3.4 Node classification (`tree_traversal`, tree/service.py:446-909)
Per node (all reads cached):
1. **Cycle guard** (patch, Edge expanded `<select>` recursion): if RuntimeId ∈ ancestor RuntimeIds → log `Cutting cyclic UIA branch` and return.
2. **Scrollable**: if type ∉ (interactive ∪ informative) and not offscreen and ScrollPattern.VerticallyScrollable (vertical required; horizontal-only ignored): node with `name = Name.strip() or AutomationId or LocalizedControlType.capitalize() or "''"`, `control_type = LocalizedControlType.title()`, bbox = raw BoundingRectangle (not clipped), **center = random point inside the central 80% of the box** (`random_point_within_bounding_box(scale_factor=0.8)` — nondeterministic; Rust should use the true center), metadata `has_focused, horizontal_scrollable, horizontal_scroll_percent(round 2, 0 if not), vertical_scrollable, vertical_scroll_percent`. Added to semantic tree when not DOM.
3. **Visible** = `area>0 && (!IsOffscreen || type==Edit || (type==ListItem && is_browser)) && IsControlElement`. Then must be `IsEnabled`.
4. **Keyboard focusable** = type ∈ {Edit, Button, CheckBox, RadioButton, TabItem, ListItem} or cached IsKeyboardFocusable.
5. **Interactive**:
   - browser && DataItem && !focusable → no;
   - !browser && Image && focusable → yes;
   - type ∈ interactive ∪ {Document}: role ∈ INTERACTIVE_ROLES and (not image-ish or focusable) → yes;
   - Group in browser: yes if ExpandCollapseState readable; or role interactive and (DefaultAction.title() ∈ DEFAULT_ACTIONS or focusable);
   - any `DocumentControl` → yes.
6. Interactive node fields: `name = Name.strip()`, `control_type = LocalizedControlType.title()` (**localized — Chinese on a zh-CN system**, which breaks `_action_for` and the DOM corrections comparing to English `'list item'`, `'link'`, `'heading'`, `'graphic'`; Rust should derive English names from ControlType IDs and keep localized only for display if desired), metadata:
   - `has_focused`, `shortcut` (AcceleratorKey), `help_text` (ASCII only);
   - Button/CheckBox: `toggle_state` `on|off` (indeterminate omitted);
   - Edit/Document/Image: `is_password`; `value = LegacyIAccessible.Value.strip() or "(empty)"`; if not password and not DOM → **word boxes** via TextPattern (`GetAllWordBoundingBoxes`, §3.5); if not password → live `TextPattern.GetSelection()[0].GetText()` → `selected_text`, `all_selected` (selection endpoints == DocumentRange endpoints);
   - ComboBox: `value`, `expand_collapse_state` expanded|collapsed|partially expanded, `is_selection_required` (bug: CanSelectMultiple overwritten), `is_selected`, `selection` = names of `Selection.Selection` elements (live `.Name` each);
   - Slider: `value`, `min`, `max` (round 2).
   - Bounding box = `element ∩ window ∩ screen_box` (`iou_bounding_box`; empty → all-zero box, center (0,0) still emitted — skip in Rust); center = `left + w//2, top + h//2`.
   - Non-DOM: appended only if `name` non-empty (word nodes appended regardless). DOM: always appended then `_dom_correction`.
7. **Informative** (DOM only, browser): Text/Image/StatusBar types, images excluded (image = ImageControl with localized `graphic` or not focusable) → `TextElementNode(Name.strip())`.
8. **Structural semantic node**: non-DOM, not offscreen, not already added, type ∈ STRUCTURAL and `Name.strip()` non-empty → `SemanticNode(element_type='structural', control_type=Localized.title())`, becomes the parent for descendants. Empty structural nodes are pruned after the walk (`_prune_structural`).
9. Children recursion (`reversed` for native, forward in DOM). Child with AutomationId `RootWebArea` in a browser → set `dom` / `dom_bounding_box`, recurse with `is_dom=True`, no semantic parent. Child `WindowControl`: if not offscreen — in DOM: width > 0.8×DOM width → `dom_interactive_nodes.clear()`; else if `Window.IsModal` → **`interactive_nodes.clear()`** (modal dialog hides the rest of that window); recurse with `is_dialog=True`.
10. comtypes VARIANT `ord() expected a character` TypeError from `comtypes/automation.py` → skip that element/subtree (patch); dead-element errors → skip subtree.

`_dom_correction` (DOM interactive post-processing, live calls): pop if element is `list item`/`item` whose first child is `link`, or `option` whose first child is `button`; Group: pop, and if focusable and its first-child chain has no interactive control and ends in TextControl → replace with node named by that text; `link` whose first child is `heading` → replace with first child (`control_type='link'`); otherwise pop if name empty.

After the walk: `_reverse_children_order(window_sem_node)` for native windows (restores left-to-right order in the text tree; `interactive_nodes` keep right-to-left order).

DOM node: `ScrollElementNode(name='DOM', control_type='DocumentControl', window_name='DOM', bbox=dom_bounding_box, metadata from cached ScrollPattern of dom element)`; Firefox stub with scroll flags false.

### 3.5 Expensive live calls (Python hot spots)
| Call | Where | Cost | Rust alternative |
|---|---|---|---|
| `GetAllWordBoundingBoxes` | every interactive Edit/Document/Image (non-password, non-DOM) | `GetPattern(TextPattern)`, `DocumentRange.GetAttributeValue(FontSize)`, then per visible range per word: `CompareEndpoints`, `GetText`, `GetBoundingRectangles`, `Move` (≥4 COM calls/word) | Cache TextPattern in the CacheRequest; fetch `GetVisibleRanges`→`GetText(-1)` once, split words locally, call `GetBoundingRectangles` only on a per-line range (TextUnit_Line) and interpolate, or drop word nodes behind a flag. Font-height shrink: `font_px = pt*dpi/72`, rect top = `bottom - font_px` when `font_px < h` (uses **system DPI**, wrong on mixed-DPI). |
| `TextPattern.GetSelection` | each focusable text control | 3–5 COM calls | Only for focused element. |
| ComboBox selection names | ComboBox | 1 + N | cached `SelectionSelection` + cached Name via a sub-CacheRequest. |
| `_dom_correction` first-child live reads | each DOM interactive | 1–3 | Subtree cache already has children. |
| `ControlFromHandle(hwnd).Name` in retry logging, `is_window_browser` psutil | per window | | Win32. |
| App launch `Exists()` | full-depth tree search every 0.5 s | seconds | `EnumWindows` filtered by pid/title every 10–20 ms, or `SetWinEventHook(EVENT_OBJECT_SHOW / EVENT_SYSTEM_FOREGROUND)`. |

### 3.6 Firefox IA2/MSAA fallback (tree/ia2.py)
- `AccessibleObjectFromWindow(hwnd, OBJID_CLIENT=0xFFFFFFFC, IID_IAccessible)`; recursive walk via `accChildCount`/`accChild(i)` (1-based, `QueryInterface(IAccessible)`; simple children skipped), `MAX_DEPTH=500`, `MAX_NODES=30000`.
- Prune subtree when `state & (STATE_SYSTEM_INVISIBLE 0x8000 | STATE_SYSTEM_OFFSCREEN 0x10000)` or empty location (depth>0). Record only inside `ROLE_DOCUMENT(0x0F)` subtrees; first visible document bbox = DOM bbox.
- Informative roles: STATICTEXT 0x29, TEXT 0x2A (+GRAPHIC 0x28 with name). Interactive roles: LINK 0x1E, PUSHBUTTON 0x2B, CHECKBUTTON 0x2C, RADIOBUTTON 0x2D, COMBOBOX 0x2E, DROPLIST 0x2F, SLIDER 0x33, LISTITEM 0x22, OUTLINEITEM 0x24, PAGETAB 0x25, BUTTONDROPDOWN 0x38, SPLITBUTTON 0x3E, or `STATE_SYSTEM_LINKED 0x400000`. Node `name = accName or accValue or role label`, `control_type = role label.title()`, metadata `has_focused (STATE_SYSTEM_FOCUSED 0x4)`, `url` (link value) / `value` (combobox/droplist/slider). Bbox clipped to window box. Results capped to remaining budget.

### 3.7 Text output (tree/views.py)
`_action_for(ctrl.lower())`: `edit→fill`, `check box|checkbox→toggle`, `combo box|combobox→select`, `slider→slide`, `radio button→select`, `document→scroll`, else `click`.

Interactive meta suffix (`_node_meta_str`), each `  [..]`: `[focused]`, `[password]`, `[value:"V"]` (if value not None and not `""`/`"(empty)"`; patch: 0.0 must show), `[range:MIN-MAX]`, `[toggle:on|off]`, `[state:expanded|collapsed|partially expanded]`, `[shortcut:K]`. (help_text, selected_text, selection, etc. are not printed.)
Scrollable meta: `[focused]`, `[v:{pct}%]`, `[h:{pct}%]`.

Semantic tree rendering (the only tree text Snapshot returns):
```
desktop
    ├── window "Untitled - Notepad"
    │   ├── menu bar "Application"
    │   │   └── (35,60) menu item "File"  [action: click]
    │   ├── (640,400) document "Text editor"  [action: scroll]  [focused]  [value:"hello"]
    │   ├── (602,388) word "hello"  [action: click]
    │   └── (1000,500) pane "Vertical"  [action: click]  [v:0.0%]
    └── window "Taskbar"
        └── (24,1060) button "Start"  [action: click]
```
- root line `desktop`; root is "last" so children get prefix `"    "`; connectors `├── `/`└── `, continuation `│   ` / `    `.
- window: `window "{name}"`; structural: `{ctrl} "{name}"`; interactive/scrollable: `({x},{y}) {ctrl} "{name}"  [action: {a}]{meta}`; browser DOM text nodes: element_type `informative` → `text "{text}"`.
- `ctrl` = control_type lowercased (localized). Empty tree root → `No elements`.
- If truncated: `\n\n... [truncated: reached the {N}-element capture limit — some elements were not visited. Narrow the view (filter by window, scroll to the area of interest, use_dom=True for a browser page) or raise WINDOWS_MCP_MAX_TREE_ELEMENTS for a complete tree.]`
- `interactive_elements_to_string` / `scrollable_elements_to_string` (flat per-window lists `window "W"` + `├── (x,y) ctrl "name"  [action: a]{meta}`, empty → `No interactive elements` / `No scrollable elements`) are computed but **not included in the response** — skip computing.

---

## 4. Screenshot capture, annotation, encoding

### 4.1 Capture (`Desktop.get_screenshot`, desktop/screenshot.py)
Sequence:
1. `gen = controller.pause_for_capture()` (if AI indicator armed: block new injected input, mark visual paused).
2. `with control_overlay.suspend_for_capture()` (global capture lock; asks the orange border indicator to hide and waits for ack — even though the overlay already has `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE=0x11)`).
3. `flash_overlay.cancel_active_flash(timeout=0.25 s)` must return True else `RuntimeError("Previous screenshot flash did not close before capture")`.
4. `screenshot_capture.capture(capture_rect)` → `(PIL.Image, backend)`.
5. `controller.resume_after_capture(gen, restored=True)` (fail-open if indicator not restored/unhealthy), then `flash_overlay.show_capture_flash(rect)` — **patched to `return` immediately** (user removed the orange-red capture flash; original: `#FF4500`, 3500 ms fade, 30 ms frames, 8 px border, 14 px blur, 6 px fullscreen inset; `WINDOWS_MCP_DISABLE_FLASH`).

Backends (`WINDOWS_MCP_SCREENSHOT_BACKEND` = `auto` | `dxcam` | `mss` | `pillow`; auto tries by priority):
| Backend | Priority | Available when | Notes |
|---|---|---|---|
| dxcam (DXGI Desktop Duplication) | 10 | dxcam importable **and capture_rect given and fully inside one output** | camera cached per (device, output); `grab(region, copy=True, new_frame_only=False)`; None frame → error. Full-desktop captures never use it. |
| mss (GDI BitBlt) | 20 | mss importable | `sct.monitors[0]` (whole virtual screen) or rect; BGRA→RGB. |
| pillow ImageGrab | 100 | always | `all_screens=True`, `bbox=` rect; fallback full grab + crop, then primary-only. |
- A backend raising `OSError/RuntimeError/ValueError/IndexError/COMError` → next. A frame with w/h ≤ 0 or failing `load()` → backend added to `_degraded_backends` for process lifetime (patch #371: dxcam on VM/RDP returns empty frames). Black frames are valid.
- `Screenshot Backend: {name}` line reports the used backend.

Rust: persistent DXGI Desktop Duplication per output (`IDXGIOutput1::DuplicateOutput`, keep the last acquired texture so "no new frame" (`DXGI_ERROR_WAIT_TIMEOUT`) returns the cached frame, `AcquireNextFrame(0..16 ms)`), map via staging texture, crop/stitch for multi-monitor and cross-monitor rects; handle `DXGI_ERROR_ACCESS_LOST` (desktop switch/UAC/lock) by recreating, fall back to GDI `BitBlt(CAPTUREBLT)` from screen DC. For "screenshot a single app" use Windows.Graphics.Capture (`IGraphicsCaptureItemInterop::CreateForWindow`, `IsBorderRequired=false`, `IsCursorCaptureEnabled=false`) — works for occluded windows; fallback `PrintWindow(PW_RENDERFULLCONTENT=2)`. Own overlays: keep `WDA_EXCLUDEFROMCAPTURE` and **skip the hide/ack round-trip** (affinity already excludes them from DXGI/WGC/BitBlt on Win10 2004+); "skip Claude window" cannot use affinity (foreign process) — use WGC per-monitor with the window cloaked/moved, or compose from per-window WGC captures; decide in the overlay/capture spec. Expected: 3–10 ms per 1080p/4K frame.

### 4.2 Annotation (`get_annotated_screenshot`, desktop/service.py:1373-1474) — only when `use_vision && use_annotation`
- Draws on a copy; offsets = capture_rect left/top, or virtual-screen left/top.
- Grid (only here, so Screenshot with default `use_annotation=false` silently ignores grid params): for i in 1..w_count-1 vertical line at `x = W*i//w_count`, horizontal similarly; color `(200,200,200,128)` (alpha ignored on RGB image → `#C8C8C8`), width 1.
- Per interactive node i (index = label): random color `#%06x` (`random.randint(0,0xFFFFFF)`), box translated and clamped to `[0,W-1]×[0,H-1]`, skip degenerate, `rectangle(outline=color, width=2)`; label text `str(i)`, font Arial (`arial.ttf`) 12 px (fallback PIL default), label size = textbbox + 4 px; position x = `right - label_w`, y = `top - label_h - 2` (if <0 → `bottom + 2`), clamped inside image; filled rect in color; text white at +2,+2. Scrollable nodes are not drawn.
- Cursor (if position known): red circle radius 15, width 3; red cross lines ±15 width 2; label `CURSOR` (red bg, white text) at `(cx+15, cy-15)`.
- Note: Screenshot tool with use_annotation=true has no nodes (tree skipped) → only cursor marker.
- Rust: draw in BGRA buffer directly (rects/lines/circle) + tiny embedded bitmap font for digits; deterministic palette (hash of index) recommended.

### 4.3 Scaling & encoding
- `MAX_IMAGE_WIDTH, MAX_IMAGE_HEIGHT = 1920, 1080`. `scale = min(WINDOWS_MCP_SCREENSHOT_SCALE (float, default 1.0, clamped [0.1,1.0], invalid → 1.0), 1920/w if w>1920 else 1, 1080/h if h>1080 else 1)`; resize to `(int(w*s), int(h*s))` with `Image.LANCZOS` (aspect preserved).
- Encode: `image.save(BytesIO, format="PNG")` (Pillow defaults: zlib level 6, no optimize) → MCP `ImageContent(mimeType="image/png", data=base64)`. (`as_bytes` path with `optimize=True` is unused by tools.)
- Rust: `fast_image_resize` (SIMD; Lanczos3 or CatmullRom for parity; Bilinear is ~2× faster) — 4K→1080p ≈ 3–6 ms; PNG via `png` crate with `Compression::Fast` + `FilterType::Sub`/adaptive, or offer JPEG (`image/jpeg`, quality ~80, `turbojpeg`/`jpeg-encoder` SIMD ≈ 3–5 ms for 1080p) behind an option; SIMD base64. Python cost today: mss ≈ 30–60 ms, LANCZOS ≈ 40–120 ms, PNG ≈ 80–250 ms.

### 4.4 Snapshot/Screenshot response format (tools/_snapshot_helpers.py:143-239)
Content list: `[TextContent, ImageContent?]`. Text pieces are passed through `remove_private_use_chars` (U+E000–F8FF, U+F0000–FFFFD, U+100000–10FFFD stripped; VS Code icon glyphs) for tree strings and `repair_surrogates` (pair UTF-16 surrogates, lone → U+FFFD; patch: emoji in a window title used to kill the whole JSON response) for all strings.

Metadata block (each line ends `\n`):
```
Cursor Position: (1234, 567)                       # Python tuple repr; "None" if outside region
Screenshot Size: (2560,1440)                       # when scale == 1.0
--- or, when scaled ---
Screenshot Original Size: (3840,2160)
Screenshot Coordinate Scale: 2.0 — image pixels are downscaled; multiply every image pixel coordinate by 2.0 before passing to Click, Move, Scroll, or any loc= argument (e.g. image pixel (200, 150) → screen coordinate (400, 300))
Visible Displays: 0:\\.\DISPLAY1 (0,0,2560,1440) primary; 1:\\.\DISPLAY2 (2560,0,4480,1080)
Selected Displays: 0,1                             # only if display given
Screenshot Region: (l,t,r,b)                       # only if region/display rect
Coordinate Space: Virtual desktop coordinates      # only with region line
Screenshot Backend: mss                            # only when vision
UI Tree: Skipped for fast screenshot-only capture. Call Snapshot when you need interactive or scrollable elements.   # Screenshot tool only
```
`coord_scale = round(1/scale, 6)`; example coords `round(200*cs), round(150*cs)`. The size/scale lines appear only when an image was produced.

Then (Python uses `dedent` on an f-string whose interpolations are unindented, so nothing is actually dedented — headers keep 4 leading spaces and the first line of each interpolated block is indented 4; byte-exact parity not required, structure is):
```

    {metadata}
    Active Desktop:
    Name
---------
Desktop 1

    All Desktops:
    Name
---------
Desktop 1
Desktop 2

    Focused Window:
    Name                Depth  Status      Width    Height    Handle
------------------  -------  --------  -------  --------  --------
Untitled - Notepad        0  Normal       1280       720    657828

    Opened Windows:
    <same table for other windows | "No windows found">
```
Snapshot appends `\n\n    UI Tree:\n    {semantic_tree or "No elements found."}`.
- Tables: `tabulate(tablefmt="simple")` — header row, dashes row (column width = max cell width, separated by 2 spaces), numbers right-aligned, strings left-aligned. Focused window absent → `No active window found`. Window row = `[name, depth, status.value, bbox.width, bbox.height, handle]`, status ∈ `Maximized|Minimized|Normal|Hidden`.
- Rust: render the same sections; suggested cleanup = no stray indentation, add z-order depth and explicit element ids.

---

## 5. Input primitive timings (Python, for removal)

| Primitive (uia/core.py) | Python sleeps | Used by |
|---|---|---|
| `OPERATION_WAIT_TIME` default | **0.5 s** after most ops | Click, RightClick, MiddleClick, SendKeys, WheelUp/Down, PressKey/ReleaseKey (when not overridden) |
| Click/Right/Middle | 50 ms down→up + waitTime | Click, Type, MultiSelect |
| WheelUp/Down(n) | 50 ms per notch + 0.5 s | Scroll |
| SendKeys | `interval` after each Unicode char / key-up, 10 ms between modifier events, `waitTime` at end | Type (0.04/0.05 per char), Shortcut (0.01/0.5) |
| Press/ReleaseKey, PressMouse/ReleaseMouse | waitTime (0.05 as called) | Scroll horiz, MultiSelect, drag |
| move | 3 ms × ≤80 steps | Move, Scroll(loc) |
| drag | 0.5 s pre-sleep + 10 ms × ≤80 (or duration) | Move drag |
| Type clear | 0.5 s pre-sleep | Type, MultiEdit |
| MultiSelect | +0.5 s after each click (+0.2 wait) | MultiSelect |
| SendInput wrapper | calls `user32.SendInput(1, ...)` **once per event** | all Unicode typing |

Rust guidelines: build `INPUT[]` and call `SendInput` once per logical action; keep checkpoints between logical steps (per char batch / per click) for takeover; tiny optional settle (e.g. 10–30 ms) only where an app must process focus (after Click before Type, before Ctrl+A). Validate points against the virtual screen for every pointer action (Python skips it for Move/Scroll/drag/MultiSelect). `MOUSEEVENTF_ABSOLUTE|VIRTUALDESK|MOVE` normalisation formula as in §1.8.

---

## 6. Virtual desktops (vdm/core.py)

- Per-thread `VirtualDesktopManager` (thread-local; `CoInitialize(None)` on creation).
- Public `IVirtualDesktopManager` CLSID `{aa509086-5ca9-4c25-8f95-589d3c07b48a}`, IID `{a5cd92ff-29be-454c-8d04-d82879fb3f1b}` (`IsWindowOnCurrentVirtualDesktop`, `GetWindowDesktopId`, `MoveWindowToDesktop`). Failure → assume on current desktop.
- Internal: `CLSID_ImmersiveShell {C2F03A33-21F5-47FA-B4BB-156362A2F239}` → `IServiceProvider {6D5140C1-7436-11CE-8034-00AA006009FA}`.QueryService(`CLSID_VirtualDesktopManagerInternal {C5E0CDCA-7B6E-41B2-9FC4-D93975CC467B}`, IID by build):
  - build ≥ 26100: `IVirtualDesktopManagerInternal {53F5CA0B-158F-4124-900C-057158060B27}`, `IVirtualDesktop {3F07F4BE-B107-441A-AF0F-39D82529072C}`; vtable after IUnknown: GetCount, MoveViewToDesktop, CanViewMoveDesktops, GetCurrentDesktop, GetDesktops, GetAdjacentDesktop, SwitchDesktop, SwitchDesktopAndMoveForegroundView, CreateDesktopW, MoveDesktop, RemoveDesktop, FindDesktop, GetDesktopSwitchIncludeExcludeViews, SetName, …
  - 22621 ≤ build < 26100: internal `{A3175F2D-239C-4BD2-8AA0-EEBA8B0B138E}`, desktop `{3F07F4BE-…}`.
  - else (Win10 19041+): internal `{F31574D6-B682-4CDC-BD56-1827860ABEC6}`, desktop `{FF72FFDD-BE7E-43FC-9C03-AD81681E88E4}`.
  - `IVirtualDesktop` methods: IsViewVisible, GetID, GetName(HSTRING), GetWallpaperPath, IsRemote.
- `get_all_desktops()`: `GetDesktops()` → for i: `GetAt(i, IID_IVirtualDesktop)` → `GetID` → name from `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops\Desktops\{GUID}` value `Name`, else `Desktop {i+1}` → `[{"id": guid, "name": name}]`. No internal manager → `[{"id":"00000000-0000-0000-0000-000000000000","name":"Default Desktop"}]`.
- `get_current_desktop()`: `GetCurrentDesktop().GetID()` then **calls get_all_desktops() again** to find the name (`Unknown` if not found). Snapshot calls both → 2 full enumerations.
- Rust: one enumeration per snapshot; the user's OS is build 26300 → 26100 IIDs (verify at runtime; on failure fall back to the default entry). Registry name lookup is cheap.

---

## 7. Other edge cases / patch notes to preserve

- `_validate_screen_point` (patch): reject outside virtual desktop instead of letting SetCursorPos clamp; negative coords valid for left/top monitors.
- `AbsoluteMouseEvent` (patch): MOVE flag mandatory with ABSOLUTE, VIRTUALDESK for multi-monitor.
- `SendKeys("")` is a no-op (patch: IndexError).
- `SetClipboardText` sizes buffer in UTF-16 units + NUL (patch for astral chars).
- Slider metadata `value` 0.0 must print (patch).
- Overlay-window filter requires empty title **and** no children (ARM64 patch).
- Fast Screenshot path skips window enumeration (apps launching/not responding hang UIA).
- `get_active_window` 3×100 ms retry for NULL foreground.
- Tree cycle cut by RuntimeId; comtypes VARIANT TypeError skip; dead element pruning; per-window exponential retry.
- `WINDOWS_MCP_EXCLUDE_PROCESSES` checked before any UIA call.
- PowerShell: `CREATE_NO_WINDOW` (no console flash/focus steal), `PYTHONHOME` stripped, registry env merge, CTRL_BREAK→taskkill tree kill.
- Snapshot errors returned as text content, not MCP errors.
- `Tree.screen_box`/`screen_size` are computed once at startup (stale after display changes) — Rust should query per call.
- Window title map for switch uses dict by title → duplicate titles: last wins.

## 8. Environment variables

| Var | Effect | Default |
|---|---|---|
| `WINDOWS_MCP_SCREENSHOT_SCALE` | float clamp [0.1,1.0] | 1.0 |
| `WINDOWS_MCP_SCREENSHOT_BACKEND` | auto/dxcam/mss/pillow | auto |
| `WINDOWS_MCP_MAX_TREE_ELEMENTS` | element budget | 500 |
| `WINDOWS_MCP_EXCLUDE_PROCESSES` | comma list of exe names skipped by tree | empty |
| `WINDOWS_MCP_PROFILE_SNAPSHOT` | 1/true/yes/on → INFO timing logs (`Snapshot profile: desktop_context_ms=… tree_capture_ms=… …`) | off |
| `WINDOWS_MCP_DISABLE_FLASH` | disable capture flash (moot; flash patched off) | off |
| `WINDOWS_MCP_WATCHDOG` | enable UIA focus watchdog | off |
| `ANONYMIZED_TELEMETRY` | `false` disables PostHog | true |
| `WINDOWS_MCP_AUTH_KEY`, `_IP_ALLOWLIST`, `_TOOLS`, `_EXCLUDE_TOOLS`, `_CORS_ORIGINS`, `_SSL_CERTFILE`, `_SSL_KEYFILE`, `_OAUTH_CLIENT_ID`, `_OAUTH_CLIENT_SECRET`, `_STATELESS_HTTP` | CLI mirrors | — |

## 9. Latency budget: Python today vs Rust target

| Tool | Python (typical) | Main Python cost | Rust target |
|---|---|---|---|
| ControlStatus | <1 ms | — | <0.1 ms |
| Screenshot (1080p–4K) | 150–500 ms | mss/GDI + LANCZOS + PNG z6 + overlay hide/ack | 8–25 ms (DXGI + SIMD resize + fast PNG/JPEG) |
| Snapshot (no vision) | 0.5–5 s+ | per-node BuildUpdatedCache, word boxes, VDM ×2, UIA window enum, psutil | 20–80 ms (Win32 window enum + Subtree cache per window, parallel) |
| Click | 550 ms (850 double) | 0.5 s waitTime | 1–5 ms |
| Type "hello" | ~1.0 s | 550 ms click + 90 ms/char | 5–20 ms |
| Scroll ×3 | ~1.7 s | 550 ms/notch | 1–5 ms |
| Move | 50–300 ms | 3 ms × steps | 1–10 ms (optional animation) |
| Drag | ~1.4 s | 0.5 s pre-sleep + steps | 20–60 ms |
| Shortcut | ~520 ms | waitTime 0.5 s | <2 ms |
| App launch | 3–20 s | 3–4 pwsh spawns + full-tree `Exists` polling | 50–300 ms to window shown (cached AppsFolder + `IApplicationActivationManager`/ShellExecuteEx + EnumWindows poll) |
| App switch | 0.05–1 s (+ get_state if stale) | | 2–20 ms |
| App resize(name) | full Snapshot | `get_state()` | 1–5 ms |
| WaitFor | n × full snapshot | | event/cheap-poll based |
| Registry / Notification | 0.5–1.5 s | pwsh spawn | <5 ms native |
| PowerShell | 0.4–1.5 s + command | pwsh spawn | warm standby process: ≈ command time + 5–20 ms |
| Process list | 100–400 ms | psutil per-process | 5–15 ms |
| DisplayInventory | ~1–5 ms | | <1 ms |
| FileSystem | ms | | ms |
