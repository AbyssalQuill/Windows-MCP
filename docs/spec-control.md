# Spec: Control workflow, overlays, screenshot pipeline

Source studied (read-only): the patched Python `windows_mcp/` tree on `PYTHONPATH` and the original `shot-no-claude.ps1` helper.
Baseline for "what the user patched": the stock install at `%APPDATA%/uv/tools/windows-mcp/Lib/site-packages/windows_mcp/`, diffed file by file.

## 0. User patches in this area (diff vs stock)

| File | Stock | Patched | Effect |
|---|---|---|---|
| `desktop/control_overlay.py` | `_BLUE=(45,145,255)` `#2D91FF`, `_AMBER=(255,170,55)` `#FFAA37` | `_BLUE=(255,190,130)` `#FFBE82` ("浅橙", light orange), `_AMBER=(217,119,87)` `#D97757` ("Claude 珊瑚橙", Claude coral) | AI-active border/cursor glow is light orange; takeover-pending is coral. The variable names are stale: `_BLUE` now holds orange. |
| `desktop/control_overlay_art.py` | renders a notice panel | `_notice_bitmap()` begins with `return None  # 去掉 AI 说明面板` | No centred "AI is controlling this computer / Press Ctrl + Alt + Shift + Backspace to take over" panel and no notice glow. Only the edge glow and the cursor aura are drawn. |
| `desktop/flash_overlay.py` | orange-red halo for 3.5 s after each capture | `show_capture_flash()` begins with `return  # 去掉截图时的橙红色闪光边框` | No post-capture flash. `cancel_active_flash()` still runs before every capture, but has nothing to cancel. |
| `site-packages/.../desktop/control.py` (stock install, backup `control.py.bak-10s-20261105-180441`) and the patched tree (same content) | user cooldown `10.0` s in 3 places in `_tick_locked` | `0.3` s | The AI gets control back 0.3 s after the user's last physical input (was 10 s). **The `wait_seconds` formula (`+10.0`) and the `start()` "recent input" check (`< 10.0`) were not updated**, so `wait_seconds` is stale and can say up to 10 s. The Rust port should report the real cooldown. |

The rest of the files in scope match stock.

---

## 1. Threads and ownership (Python today)

| Thread | Created by | Owns / does | Cadence |
|---|---|---|---|
| asyncio main loop | FastMCP | MCP transport, `ControlToolGate` middleware, `ControlNotifier` | event-driven |
| `windows-mcp-uia` (one thread, `ThreadPoolExecutor(max_workers=1)`) | `infrastructure/thread_affinity.py` at import time (`_executor.submit(_initialize_uia_worker).result()`) | Every UIA/comtypes call. The UIA client is created there by `import windows_mcp.uia`. Tools decorated `with_analytics(..., run_sync_in_thread=False)` run here through `run_uia_affine` (for example `Snapshot`, `Scrape`). | serial |
| asyncio default thread pool | `asyncio.to_thread` | Sync tools with `run_sync_in_thread=True` (for example `Screenshot`), `controller.begin_call`, async overlay updates | — |
| `windows-mcp-input` | `ControlCoordinator.start()` | WH_MOUSE_LL and WH_KEYBOARD_LL hooks, raw-input sink window, message pump, coordinator event queue, lease ticks, hook rotation | blocks in `MsgWaitForMultipleObjectsEx(..., 10 ms, QS_ALLINPUT=0x04FF, MWMO_INPUTAVAILABLE\|MWMO_ALERTABLE=0x6)` |
| `windows-mcp-input-watch` | `ControlCoordinator.start()` | Watchdog: renews the input-suppression deadline, fails open on any fault | 250 ms |
| `windows-mcp-control-indicator` | `control_overlay.start()` | Owns every border and cursor HWND; draws, shows, hides | `Condition.wait(timeout=0.05)` → 50 ms tick, woken at once by `change()` |
| `windows-mcp-flash` (one per flash) | `show_capture_flash` | Disabled by a patch | 30 ms frames |

Locks: `ControlCoordinator._lock` (threading.Lock); overlay module `_lock` (Lock, guards `_instance`); overlay `_capture_lock` (**RLock**, serialises captures against activation); `_Indicator.condition`; `InputLedger._lock` (RLock); `ControlToolGate._call_lock` (asyncio.Lock, which **serialises every tool call server-wide**).

Process DPI: `uia/core.py` calls `SetProcessDpiAwareness(PerMonitorDpiAware=2)` at import (per-monitor v1). All geometry is in physical pixels. Rust: use `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` in the manifest.

`infrastructure/eventloop.py`: `install_selfpipe_guard()` (called first in `main`) monkey-patches `BaseSelectorEventLoop._read_from_self`. On lock and unlock, Windows tears down asyncio's loopback self-pipe, and the loop then spins at 100% CPU (CPython #156333, repo issue #392). The guard catches OSError, detects EOF with `recv(1, MSG_PEEK)`, and rebuilds the pipe (it warns once at 20 rebuilds). **Rust/tokio uses IOCP, so this does not apply.** Still, run the server for hours across lock/unlock and check that CPU stays idle and that no socketpair is used for wakeups.

---

## 2. Control session (ownership lease) — `desktop/control.py`

Singleton `ControlCoordinator(mouse_takeover_units=120, mouse_takeover_pixels=120)`. Both thresholds can be overridden from `~/.windows-mcp/config.toml`, section `[control]`, keys `mouse_takeover_units` and `mouse_takeover_pixels` (strict int, **40..2000**, otherwise a config error). They are applied in the lifespan before the hooks are installed.

### 2.1 State

Internal `_state` ∈ `unavailable | ready | user | ai | takeover_pending`. Initial: `unavailable`. Each change bumps `_generation += 1`.

Reported snapshot (`status()`, `ControlStatus` tool, error payloads):

```
state = "user"             if _fast_takeover
      = "takeover_pending" if _fast_pending and _state == "ai"
      = _state             otherwise
wait_seconds = max(0, max(_last_user, _last_physical_event) + 10.0 - now)  if state=="user" else 0.0   # stale 10 s (see §0)
→ {"state": str, "generation": int, "wait_seconds": float}
```

Flags: `_suppress` (the hooks swallow physical input), `_deadline` (monotonic time; suppression is valid only while `now <= _deadline`), `_visual_armed`, `_visual_paused`, `_visual_event_stamp`, `_emergency`, `_fast_takeover`, `_fast_pending`, `_rotating`, `_rotate`, `_active_calls`, `_lease_until`, `_last_user`, `_last_physical_event`, `_last_move`, `_point_origin`, `_raw_origin{device:(x,y)}`, `_raw_device`. Sets: `_pressed` (physical VKs held), `_mouse_down` (physical buttons held: 1=L, 2=R, 3=M, 4=X1, 5=X2), `_delivered_keys` and `_delivered_mouse` (physical downs that were **not** swallowed), `_quarantine` (chord keys swallowed until released).

`_set_locked(new)` (no-op if unchanged): set state; if new≠ai → `ledger.block_new()`; generation++; `_visual_armed = (new=="ai" and health_probe is None)` (in production a probe exists, so this is always False → the AI must be armed later by `arm_visible`); `_visual_paused=False`; `_visual_event_stamp=_last_physical_event`; clear point and raw origins; if new≠takeover_pending → `_fast_pending=False`; `_suppress = _visual_armed and not _emergency`; `_deadline = now+1.0 if _suppress else 0`.

### 2.2 Transitions (`_tick_locked`, run about every ≤10 ms by the input thread through a `("tick",)` event, and also on `status()` and `begin_call`)

| From | Condition | To |
|---|---|---|
| ready | `now - last_physical < 0.3` | user (`last_user = last_physical`) |
| user | no held keys/buttons and `now - max(last_user,last_physical) >= 0.3` | ready |
| takeover_pending | no mouse button held and `now - last_move >= 0.3` | ai if `_active_calls` or `now < _lease_until`, else ready |
| ai | `_active_calls == 0` and `now >= _lease_until` | user if physical input in last 0.3 s, else ready |

Event-driven transitions (`_handle`, input thread):

| Event | State | Effect |
|---|---|---|
| any `key`/`point`/`raw` | ai and not `_visual_armed` | → user (input reached apps while the indicator was not armed) |
| `hotkey` (takeover chord) | ai / takeover_pending | → user, `_fast_takeover=False` |
| `key`/`point`/`raw` | ready / user | → user (refresh `_last_user`) |
| `point` with WM_MOUSEMOVE (0x200) | ai / pending | `_candidate_locked`: ai→takeover_pending, `_last_move=now`; first point sets the origin; `hypot(dx,dy) >= mouse_takeover_pixels` (120 px) → user |
| `raw (device,dx,dy)` | ai / pending | candidate as above; a different device resets the accumulators; accumulate per device; `hypot >= mouse_takeover_units` (120 raw units) → user |

Wheel and button `point` events while armed in ai: swallowed, no state change. A held button blocks the next `begin_call` with `PHYSICAL_INPUT_HELD`.

### 2.3 Lease lifecycle (what "the AI is controlling" means)

- **Begin**: every MCP tool call except `ControlStatus` goes through `ControlToolGate.on_call_tool`. This includes read-only tools such as Screenshot, Snapshot and FileSystem.
  1. `notifier.remember(ctx)`.
  2. `reject_user_state()`: if `status().state ∉ {ready, ai}`, raise a ToolError (below).
  3. Acquire the global `_call_lock`, polling with a 0.1 s timeout and re-running `reject_user_state()` on each timeout. **One tool runs at a time.**
  4. `token = await to_thread(controller.begin_call(name))`, shielded from cancellation. If cancelled mid-ack, wait for the worker, then `end_call(token)`.
  5. `begin_call`: tick; if `_pressed` or `_mouse_down` → `ControlBlocked("PHYSICAL_INPUT_HELD")`; if emergency / fast_takeover / fast_pending / rotating / visual_paused / state∉{ready,ai} → `USER_CONTROL` (user), `TAKEOVER_PENDING`, or `CONTROL_UNAVAILABLE`; `ledger.enable()` (a RuntimeError here → fail open + `CONTROL_UNAVAILABLE`); `_set_locked("ai")`; `_active_calls += 1`; `token = generation`.
  6. If the state changed (ready→ai), `_notify` runs **synchronously on this worker thread** with `_begin_notification.active=True`. The `show_control_state` listener sees `visible_ack_required()` and calls `apply_control_state` inline. That calls `control_overlay.set_active(True, generation)`, which **blocks until the indicator thread has drawn and shown the border** (timeout 3 s), then `controller.arm_visible(gen)`. So the first call of a lease pays the full overlay build. Calls inside an existing lease do not wait.
  7. Gate sets the contextvars `current_token=token` and `current_steps=StepCounter()`; `controller.checkpoint(token)` (fails if arming did not happen); `await call_next`.
  8. `finally`: reset the contextvars; `end_call(token)`: `_active_calls -= 1`; when it reaches 0 in ai or pending → `_lease_until = now + 15.0`.
- **Lease hold**: the state stays `ai` (border visible, physical input swallowed) for **15 s after the last tool call finishes**, then the tick moves to ready and the border hides.
- **End**: lease expiry; user takeover (mouse move ≥120 px or 120 raw units, Esc, or chord Ctrl+Alt+Shift+Backspace); fault → unavailable.
- **`arm_visible(gen)`**: proceeds only if still ai, same generation, not paused, `_last_physical_event == _visual_event_stamp` (no physical input since the state change), nothing held, and not fast_takeover/pending/emergency. Then `ledger.enable()`, `_visual_armed=True`, `_deadline=now+1`, `_suppress=True`. It re-checks the stamp afterwards, and on a race undoes everything and calls `ledger.block_new()`.
- **Per-step checkpoints** (in `desktop/service.py` input methods): `checkpoint_current()` before every injected step and `record_step_current()` after it. Steps are a click, each typed character, each wheel notch, each drag/move interpolation step, and each multi_select click. `checkpoint(token)` raises `ControlBlocked("CONTROL_PREEMPTED", status + {"executed_steps": n})` unless state=ai, generation==token, no fast_takeover/pending/rotating/emergency, and `_suppress`.
- `ControlStatus` tool: `{"state","generation","wait_seconds"}` dict; read-only; bypasses the gate (does not extend the lease). It is always kept by the `--tools`/`--exclude-tools` filters.

### 2.4 Error contract seen by the model (ToolError text = JSON, `ensure_ascii=False`)

```
{"code": "USER_CONTROL" | "TAKEOVER_PENDING" | "CONTROL_UNAVAILABLE" | "PHYSICAL_INPUT_HELD" | "CONTROL_PREEMPTED",
 "status": {"state": "...", "generation": N, "wait_seconds": F [, "executed_steps": N]}}
```

`InputUnavailable("AI input is unavailable")` from the ledger is mapped to `CONTROL_UNAVAILABLE` if state==unavailable, otherwise `CONTROL_PREEMPTED`, with `executed_steps`.

### 2.5 Physical input hooks — `control_hooks.py`, `control_win32.py`

Install (input thread): `RegisterClassExW` with class `WindowsMCPControl{thread_ident}` → `CreateWindowExW(0, cls, cls, 0, 0,0,0,0, NULL, NULL, hInst, NULL)` (hidden top-level window) → `RegisterRawInputDevices({usUsagePage=1, usUsage=2 (mouse), dwFlags=RIDEV_INPUTSINK 0x100, hwndTarget=hwnd})` → `SetWindowsHookExW(WH_MOUSE_LL=14, cb, GetModuleHandleW(NULL), 0)` and `SetWindowsHookExW(WH_KEYBOARD_LL=13, ...)`. On failure, unhook both and raise. `_ready.set()`; `start()` waits 3 s.

Loop: `_thread_beat=now`; `PeekMessageW(PM_REMOVE)` drain + Translate/Dispatch; handle up to 128 queued events; `_handle(("tick",))`; **re-install the hooks every 5 s** or when `_rotate` is set (`_rotating=True` during the swap, so checkpoints preempt). New hooks go in before old ones are removed. This guards against Windows silently dropping LL hooks after `LowLevelHooksTimeout`. Then `_recover_after_rehook()`; then `MsgWaitForMultipleObjectsEx(0, NULL, 10, QS_ALLINPUT, MWMO_INPUTAVAILABLE|MWMO_ALERTABLE)`. The comment explains that an LL hook is delivered on the installing thread, so any sleep there adds latency to every SendInput and every physical event. Exit: unhook, `RIDEV_REMOVE (1)`, DestroyWindow, UnregisterClass.

Mouse hook `physical_mouse(code,wparam,lparam)`:
- `code<0` → CallNextHookEx.
- `MSLLHOOKSTRUCT.flags & LLMHF_INJECTED(1)` → pass (the AI's SendInput is not affected). Note: `LLMHF_LOWER_IL_INJECTED(2)` is not checked.
- `_last_physical_event=now`. If WM_MOUSEMOVE and `_suppress` → `_fast_pending=True`, `ledger.block_new()`. This pauses the AI before the coordinator has even seen the event.
- Track buttons: 0x201/0x202 L, 0x204/0x205 R, 0x207/0x208 M, 0x20B/0x20C X with `HIWORD(mouseData)` 1|2 → 4|5.
- Queue `("point", x, y, wparam)`. A full queue (4096) → fail open.
- If `_suppress && !_emergency`: if `now <= _deadline` → **return 1 (swallow)**, else fail open.
- Otherwise update `_delivered_mouse` and call CallNextHookEx. Any exception → fail open and pass.

Keyboard hook `physical_key`:
- `KBDLLHOOKSTRUCT.flags & LLKHF_INJECTED(0x10)` → pass.
- `_last_physical_event=now`; `down = wparam ∈ {WM_KEYDOWN 0x100, WM_SYSKEYDOWN 0x104}`; `was_down = vk ∈ _pressed`; update `_pressed`.
- If vk is in `_quarantine`: on up, remove it and queue `("key",)`; always return 1.
- **Takeover chord**: down of `VK_BACK 0x08`, not auto-repeat, not already fast_takeover, `_suppress`, and the normalised held set ⊇ {0x10 Shift, 0x11 Ctrl, 0x12 Alt, 0x08}. Normalisation: 0xA0/A1→0x10, 0xA2/A3→0x11, 0xA4/A5→0x12. Then quarantine those held keys, `_fast_takeover=True`, `_suppress=False`, `ledger.block_new()`, queue `("hotkey",)`, return 1.
- Otherwise queue `("key",)`; swallow if suppressed and inside the deadline; update `_delivered_keys`.

Raw input (`WM_INPUT 0xFF` on the sink window): `GetRawInputData(lparam, RID_INPUT 0x10000003, …, sizeof(RAWINPUTHEADER))`. Ignore it if `dwType != RIM_TYPEMOUSE(0)`, `hDevice == NULL` (SendInput-injected and some touchpads: "null devices are ambiguous"), or `usFlags & MOUSE_MOVE_ABSOLUTE(1)`. Otherwise `_last_physical_event=now`; if suppressed → `_fast_pending=True` and block the ledger; queue `("raw", hDevice, lLastX, lLastY)`.

So, while the AI is armed, the user's **keyboard, clicks and wheel are swallowed**. The first physical mouse move is swallowed but drops the state to takeover_pending, which turns suppression off. After that the move is delivered, and 120 px of travel → user.

### 2.6 Watchdog and fail-open (`_watch`, 250 ms)

- `_emergency` → `_mark_unavailable()` (ledger `release_all`, non-blocking lock → unavailable, notify).
- Fail open and mark unavailable if: the input thread is dead, `now - _thread_beat > 1.0`, `!overlay.is_healthy()` (indicator thread dead, stopping, errored, or **heartbeat older than 1.0 s**), or `!_interactive_desktop()`.
- `_lock.acquire(blocking=False)` failing → fail open (note: plain lock contention at that instant also trips emergency; this may be spurious).
- Otherwise: if ai, armed and not fast_takeover → `_deadline = now+1.0`, `_suppress=True`; else `_suppress=False`.
- So if the watchdog dies, the hooks stop swallowing input within 1 s.

`_fail_open()`: `_suppress=False`, `_deadline=0`, block the ledger, `_emergency=True`, `_rotate=True`, wake the watchdog (it must not wait on SendInput or the ledger lock inside a hook).
`_recover_after_rehook()` (after a rotation while in emergency): `release_all`; if holds remain → stay in emergency; require a healthy indicator and an interactive desktop; then `ledger.enable()`, clear emergency/fast flags, `_last_user=now`, → **user** (then ready after 0.3 s).

`_interactive_desktop()`: `WTSQuerySessionInformationW(NULL, WTS_CURRENT_SESSION 0xFFFFFFFF, WTSConnectState 8)` must equal `WTSActive (0)`, **and** `OpenInputDesktop(0, FALSE, DESKTOP_READOBJECTS 0x1)` + `GetUserObjectInformationW(UOI_NAME 2)` must equal `"default"` (case-insensitive; Winlogon means UAC or lock screen).

`start()`: needs an interactive desktop, **otherwise RuntimeError, which aborts the whole server lifespan** (starting while locked kills the server; Rust should start in `unavailable` and recover instead). `release_all`, `enable`, clear flags, start the threads, then → user if physical input was seen in the last 10 s, else → ready. `stop()`: unsuppress, block, join (2 s / 1 s), → unavailable, `release_all`, notify, clear the sets.

`_notify(result)`: if state≠ai, `release_all()` under the lock first (same generation only; on failure fail open → unavailable). Then call every listener, swallowing their exceptions.

### 2.7 Input ledger — `control_ledger.py`

Records AI-injected *held* inputs so that they are always released. Names in use: `"key:shift"` (horizontal scroll), `"key:ctrl"` (multi_select), `"mouse:left"` (drag).
- `press(name, send_down, send_up, physical_down_delivered)`: under the RLock; `_blocked` → raise `InputUnavailable("AI input is unavailable")` (a ToolError); duplicate name → RuntimeError; **record before injecting**; keep the lock through `send_down()` so the watchdog cannot send the up before the down; if `send_down` raises → release.
- `release(name)`: send the up **only if** `physical_down_delivered()` is False. If the user's own physical down reached the app, their up will clear it, and an injected up would steal the key. `physical_key_down(vk)` checks `_delivered_keys` including L/R aliases.
- `block_new()` sets an atomic flag (safe inside hooks). `enable()` raises if any hold remains. `release_all()` releases each hold and re-raises the first error.

### 2.8 Notifications — `tools/control_notifications.py`

`ControlNotifier`: subscribes to the coordinator. Listener callbacks hop through `loop.call_soon_threadsafe(_enqueue)`. Events are batched for **20 ms** (`call_later(0.02)`), sorted by generation, and anything with generation ≤ last dispatched is dropped. An event fires only on:
- `user` entered from ready/ai/takeover_pending → `"USER_CONTROL"`
- `ready` entered from user → `"AI_CONTROL_AVAILABLE"`

Delivery: `session.send_log_message(level="notice", data={"event": E, "status": status}, logger="windows-mcp.control")`, which is the MCP `notifications/message` notification. Sessions are remembered on each tool call (only from the same loop). TTL is 60 s (infinite for stdio). A reaper runs every 10 s. Push is disabled for `streamable-http --stateless-http`. A failed send drops the session.

### 2.9 Indicator wiring — `__main__.py::_build_mcp`

```
apply_control_state(status):  # skip if status.generation != controller.status().generation
  ai               -> control_overlay.set_active(True, generation) ; if applied: controller.arm_visible(gen)
  takeover_pending -> control_overlay.set_pending(True, generation)
  else             -> control_overlay.set_active(False, generation)
  any exception    -> controller._fail_open()   # a missing indicator invalidates the lease
show_control_state(status):   # the subscribed listener
  if on the input thread, or not (state=="ai" and visible_ack_required()):
      loop.call_soon_threadsafe(create_task(to_thread(apply_control_state, status)))  # async, never block the hook thread
  else: apply_control_state(status)  # synchronous: begin_call waits for the visible border
```

Lifespan order: `Desktop()` → focus WatchDog → set thresholds → `control_overlay.start()` → `controller.set_health_probe(control_overlay.is_healthy)` → `controller.start()` → `notifier.start()`. Shutdown in reverse: `notifier.close()` → `controller.stop()` → `control_overlay.stop()`.

---

## 3. Orange border and cursor aura — `control_overlay.py`, `control_overlay_art.py`, `overlay_bitmap.py`

### 3.1 Constants

| Name | Value | Meaning |
|---|---|---|
| `_BORDER` | **56 px** | glow depth per screen edge, clamped to `min(56, w//2, h//2)` |
| `_CURSOR_SIZE` | **88 px** | cursor aura window, square |
| `_NOTICE_GLOW_PAD` | 32 px | notice aura padding (the notice is disabled) |
| `_BREATH_PERIOD_SECONDS` | **3.0 s** | breathing period |
| `_BREATH_MIN_ALPHA` | **140** | min `SourceConstantAlpha` (max 255) |
| `_REFRESH_SECONDS` | **0.05 s** | indicator thread tick |
| Active colour (`_BLUE`) | **#FFBE82** (255,190,130) | state ai |
| Pending colour (`_AMBER`) | **#D97757** (217,119,87) | state takeover_pending |
| `_WDA_EXCLUDEFROMCAPTURE` | 0x11 | set on every layer |
| Notice text (unused) | `"AI is controlling this computer"`, `"Press Ctrl + Alt + Shift + Backspace to take over"` | panel colour (8,42,88) at 80% alpha, radius 22, Segoe UI Semibold / Segoe UI |

### 3.2 Geometry (per monitor, from `EnumDisplayMonitors` → `GetMonitorInfoW.rcMonitor`: the full monitor including the taskbar, physical px)

`B = min(56, width//2, height//2)`. Four windows per monitor:

| Strip | x, y, w, h |
|---|---|
| top | `left, top, width, B` |
| bottom | `left, bottom-B, width, B` |
| left | `left, top+B, B, height-2B` |
| right | `right-B, top+B, B, height-2B` |

The top and bottom strips contain the corner squares, so the side strips never overlap them (no double blending). Plus one global cursor window, 88×88, centred on `GetCursorPos()`. Total windows = 4×monitors + 1.

### 3.3 Pixels

Edge glow, per strip. `extent = min(56, strip thickness)`. For depth `d` in pixels from the screen edge:

```
alpha(d) = 0                                   if d >= extent-1
         = round(240 * (1 - d/(extent-1)) ** 1.4)   otherwise      # 240 at the edge, smooth fade inward
```

Colour is flat RGB (#FFBE82 or #D97757); only alpha varies. There is no separate outline ("Let the gradient itself reach the edge"). Corners in the top/bottom strips use `alpha(min(depth_from_horizontal_edge, depth_from_vertical_edge))`, which is a **square (Chebyshev) corner: corner radius 0**, with no diagonal seam.

Cursor aura (88×88). Centre `h=43.5`, `r=hypot(x-h, y-h)`:

```
clear_center = 1 - exp(-0.5 * (max(0, r-1)/5)^2)    # transparent hole in the middle
outer_glow   = exp(-0.5 * (r/20)^2)
edge_fade    = clamp((43.5 - r)/8, 0, 1)
alpha        = round(230 * clear_center * outer_glow * edge_fade)
```

The result is a soft ring that peaks around r≈7–12 px, has a clear centre so the real cursor shows through, and has no hard contour. It uses the same colour as the border. There is no arrow art today: the user wants a new Codex-style white-gold arrow pointer (§7.4).

Premultiply (`premultiplied_bgra`): PIL RGBA → BGRA bytes, `c = c*a//255`. Pixels with `a==0` are forced to RGB 0. With `intensity<1`, `a = a*int(intensity*255)//255` first. This is a pure Python loop over every pixel.

Breathing: `opacity(t) = round(140 + 115 * (1 + cos(2πt/3.0)) / 2)`, where t counts from the moment the indicator becomes active. It starts at 255 (bright), goes down to 140 at 1.5 s, and is back at 255 at 3 s. It is applied as `BLENDFUNCTION.SourceConstantAlpha` to every layer with `breathes=True` (all edges and the cursor aura). The effective edge alpha is therefore 240×opacity/255, which is **132..240**.

### 3.4 Windows

`flash_overlay._create_layered_window`: `RegisterClassExW` **once per window** (unique class name `WindowsMCPControl_{mon}_{side}_{id:x}`, style 0, no cursor or brush). The WndProc calls `PostQuitMessage(0)` on WM_DESTROY, which is a latent bug: it posts WM_QUIT to the indicator thread on every layer destroy. Harmless only because the pump filters by hwnd.
`CreateWindowExW(exStyle, cls, "windows-mcp-flash", WS_POPUP 0x80000000, x, y, w, h, NULL, NULL, hInst, NULL)`.

| ex-style | hex |
|---|---|
| WS_EX_LAYERED | 0x00080000 |
| WS_EX_TRANSPARENT (click-through) | 0x00000020 |
| WS_EX_TOPMOST | 0x00000008 |
| WS_EX_TOOLWINDOW (no taskbar/Alt-Tab) | 0x00000080 |
| WS_EX_NOACTIVATE | 0x08000000 |

- Content: `_push_bitmap()` does `GetDC(NULL)` → `CreateCompatibleDC` → `CreateDIBSection` (32 bpp, `biHeight=-h` top-down, BI_RGB) → `memmove` pixels → `SelectObject` → `UpdateLayeredWindow(hwnd, screenDC, &pos, &size, memDC, &(0,0), 0, &{AC_SRC_OVER, 0, opacity, AC_SRC_ALPHA}, ULW_ALPHA 2)`. Then it frees everything. **This runs on every opacity change, i.e. every tick, for every layer.** A comment warns that `SetLayeredWindowAttributes` reports success but replaces the per-pixel bitmap, so the code never uses it.
- Capture exclusion: `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` on every layer; failure is only logged ("display affinity unavailable"). Even so, the code **also hides every layer during its own captures** (§4), and the comment says the affinity "only affects other capturers".
- Show: `ShowWindow(SW_SHOWNA 8)` + `SetWindowPos(HWND_TOPMOST -1, 0,0,0,0, SWP_NOSIZE|SWP_NOMOVE|SWP_NOACTIVATE|SWP_SHOWWINDOW = 0x53)`, then verify `IsWindowVisible`, else raise. Topmost is asserted only at show time and not maintained later.
- Hide: `ShowWindow(SW_HIDE 0)` and verify `!IsWindowVisible`.
- Cursor follow: on each 50 ms tick (≈20 Hz, visibly laggy), `GetCursorPos` → `SetWindowPos(HWND_TOPMOST, x-44, y-44, 0, 0, SWP_NOSIZE|SWP_NOACTIVATE)` if the position changed.
- Bug-workaround comment: `_user32.GetCursorPos.argtypes = [POINTER(wintypes.POINT)]`. `ctypes.windll.user32` is process-global, and an earlier private POINT struct broke every other GetCursorPos caller, including Screenshot/Snapshot cursor tracking. Not relevant to Rust.

### 3.5 Indicator thread state machine (`_Indicator._run`)

Desired state: `active`, `pending`, `suspended` (a counter), `version`; the thread acknowledges by setting `applied = version`. `change(active?, pending?, suspended=±1, generation?)` bumps the version, notifies, and **waits until applied ≥ version (3 s timeout)**. On timeout it sets a sticky error, so `is_healthy()` stays False forever and control remains unavailable until restart. A stale generation (`< self.generation`) is ignored (returns False), so an old "show" cannot override a newer takeover hide. A negative `suspended` → error.

Per tick (wait ≤50 ms):
1. If `active`:
   - on the first active tick: `breath_started=now`;
   - `current_rects = _monitor_rects()` (**full `GetDisplays()` every tick**: EnumDisplayDevicesW loop + EnumDisplayMonitors + GetMonitorInfoW + GetDpiForMonitor + EnumDisplaySettingsW per monitor);
   - if nothing is built yet, the rects changed, or **`pending` changed** → destroy everything and `_build_layers(rects, pending)`. Changing colour rebuilds every window and re-renders every bitmap in Python;
   - if `suspended`: hide all layers and the ring;
   - else: set the breath opacity on breathing layers, and on the ring if not pending; show if hidden (the ring only when not pending); move the ring to the cursor; when pending, hide the ring.
2. If not active and visible: hide everything (windows are kept for reuse).
3. `_pump_messages(hwnd)` for each layer: `PeekMessageW(hwnd filter, PM_REMOVE)`.
4. `heartbeat=now`, `applied=version`, `notify_all`.

`set_active(True)` and `set_pending(True)` take `_capture_lock`, so they wait for any capture in progress. `set_active(False)` does **not**, so a takeover hides the border immediately, and the capture's final resume leaves it hidden.

Visual result for the user: four soft light-orange glows along every monitor edge, about 56 px deep, breathing with a 3 s period, plus a soft orange halo around the mouse. On the first physical mouse move the glow turns coral and the halo disappears. After 0.3 s of stillness it returns to orange; after 120 px of travel it hides (user control).

---

## 4. Capture path — `desktop/service.py::get_screenshot`, `desktop/screenshot.py`

```
get_screenshot(capture_rect):
  gen = controller.pause_for_capture()   # if ai+armed: unsuppress, visual_paused=True, stamp, ledger.block_new()
  with control_overlay.suspend_for_capture():   # _capture_lock; change(suspended=+1) -> thread hides ALL layers, ack
      if not flash_overlay.cancel_active_flash(timeout=0.25): raise RuntimeError("Previous screenshot flash did not close before capture")
      image, backend = screenshot_capture.capture(capture_rect)
  # exit: change(suspended=-1) -> thread re-shows all layers (ShowWindow+SetWindowPos each), ack
  controller.resume_after_capture(gen, restored=True/False)   # not restored or probe fails -> _fail_open(); else unpause + arm_visible
  flash_overlay.show_capture_flash(capture_rect)              # no-op (patched)
```

**Hence the border disappears for the whole capture** (two indicator round trips plus the backend time, about 50–300 ms), and physical input is released during that window. While paused, `begin_call` refuses (`visual_paused`) and `checkpoint` preempts. The user wants the Rust version to keep the border on screen and only brighten it slightly. Use the affinity that is already set (§7.2).

Backend chain (`WINDOWS_MCP_SCREENSHOT_BACKEND` = `auto|dxcam|mss|pillow`; an unknown value warns and uses auto). Auto order is by priority:

| Backend | Priority | Availability | How |
|---|---|---|---|
| `dxcam` | 10 | **only when `capture_rect` is not None and lies entirely inside one DXGI output** (full-desktop captures never use it) | DXGI Desktop Duplication. Camera cached per `(device_idx, output_idx)`; `grab(region, copy=True, new_frame_only=False)`; region is output-relative; `None` frame → error |
| `mss` | 20 | if importable | GDI `BitBlt` of the virtual screen (`monitors[0]`) or of the rect → RGB |
| `pillow` | 100 | always | `ImageGrab.grab(all_screens=True, bbox=…)`; on error, fall back to a full grab + crop, then to the primary screen only |

- A backend raising OSError/RuntimeError/ValueError/IndexError/COMError → the next one.
- An "unusable" frame (None, 0-size, `load()` fails) → that backend is added to `_degraded_backends` **for the rest of the process** (issue #371: dxcam on VM/RDP returns empty frames). Black frames are deliberately accepted (lock screen, screensaver).
- Final fallback: pillow.

Post-processing (`Desktop.get_state` with use_vision):
- Scale: `WINDOWS_MCP_SCREENSHOT_SCALE` (default 1.0, invalid → 1.0, clamped to [0.1, 1.0]). Then `scale = min(scale, 1920/w if w>1920, 1080/h if h>1080)`; `Image.resize(LANCZOS)` if scale≠1.
- Annotation (`use_annotation`): every interactive node gets a box with a random `#rrggbb` outline, 2 px wide, and a label with its index (Arial 12; label background = box colour, white text, placed above the top-right corner, or below if there is no room). Grid: drawn only if **both** `width_reference_line` and `height_reference_line` are set (`(200,200,200,128)`, 1 px). Cursor marker: red circle r=15 width 3, a crosshair, and a red "CURSOR" label. **The cursor is drawn only in annotated mode.**
- Encode: `_snapshot_helpers` → `PIL.save(format="PNG")` (zlib level 6, slow), returned as `fastmcp Image(format="png")`.
- Profiling: env `WINDOWS_MCP_PROFILE_SNAPSHOT=1` logs per-stage ms.

---

## 5. Tools in scope — `tools/snapshot.py`, `tools/_snapshot_helpers.py`

### 5.1 `Snapshot` (annotations: readOnly, non-destructive, idempotent, closed-world; runs on the UIA thread via `run_sync_in_thread=False`)

| Param | Type | Default | Notes |
|---|---|---|---|
| `use_vision` | bool \| "true"/"false" str | False | include an image |
| `use_dom` | bool\|str | False | browser DOM; requires `use_ui_tree` (else `ValueError("use_dom=True requires use_ui_tree=True")`) |
| `use_annotation` | bool\|str | **True** | boxes, labels and cursor on the image |
| `use_ui_tree` | bool\|str | True | False skips window enumeration and the tree |
| `width_reference_line` | int\|None | None | grid columns (the description wrongly says `width_reference_lines`) |
| `height_reference_line` | int\|None | None | grid rows |
| `display` | list[int]\|None | None | zero-based active display indices; deduplicated; bool or negative → ValueError `"display must be a JSON array of zero-based active display indices, for example [0] or [0,1]"` / `"display must contain only zero-based active display indices"`; unknown index → `"Invalid display index {i}. Available displays: 0,1"` |
| `region` | list[int] \| JSON str \| None | None | `[l,t,r,b]` virtual-desktop px; overrides display; must have r>l and b>t and overlap the virtual screen (`"region [..] does not overlap the virtual screen bounds (l,t,r,b)"`); **not clipped**, the capture uses the rect as given |

Bool parsing: `value is True or (str and value.lower()=="true")`.

### 5.2 `Screenshot` (same annotations; runs in the generic thread pool)

Params: `use_annotation` (False), `width_reference_line`, `height_reference_line`, `display`, `region`. Forces `use_vision=True, use_dom=False, use_ui_tree=False` and adds the note line.

### 5.3 Response format (text, then an optional PNG image)

Metadata lines, in this order:

```
Cursor Position: (x, y)                       # Python tuple repr; "None" when outside region
Screenshot Original Size: (W,H)               # only if scale < 1
Screenshot Coordinate Scale: {round(1/scale,6)} — image pixels are downscaled; multiply every image pixel coordinate by {k} before passing to Click, Move, Scroll, or any loc= argument (e.g. image pixel (200, 150) → screen coordinate ({round(200*k)}, {round(150*k)}))
Screenshot Size: (W,H)                        # instead of the two lines above when scale == 1
Visible Displays: 0:\\.\DISPLAY1 (l,t,r,b) primary; 1:\\.\DISPLAY2 (l,t,r,b)
Selected Displays: 0,1                        # only if display given
Screenshot Region: (l,t,r,b)                  # only if a capture rect exists (region or display)
Coordinate Space: Virtual desktop coordinates
Screenshot Backend: mss                       # dxcam|mss|pillow
UI Tree: Skipped for fast screenshot-only capture. Call Snapshot when you need interactive or scrollable elements.   # Screenshot only
```

Then the sections `Active Desktop:` / `All Desktops:` / `Focused Window:` / `Opened Windows:`. Tables use `tabulate(tablefmt="simple")` with headers `Name`, or `Name Depth Status Width Height Handle`. Fallbacks: `No active window found`, `No windows found`. Snapshot also appends `\n\nUI Tree:\n{semantic_tree or "No elements found."}`.

Quirk: the f-string is passed to `dedent` with multi-line values interpolated at column 0, so nothing is dedented and the template lines keep a **4-space indent** (`"    Active Desktop:"`).

Processing applied: Private Use Area characters are stripped from the tree strings, and UTF-16 surrogates are repaired in every string. The emoji fix matters because a lone surrogate makes the strict UTF-8 JSON encoder reject the whole response.

Wasted work to drop: `interactive_elements_to_string()` and `scrollable_elements_to_string()` are computed but never returned.

Errors are returned as text, not raised: `Error capturing desktop state: {e}. Please try again.` / `Error capturing screenshot: {e}. Please try again.`

---

## 6. `shot-no-claude.ps1` algorithm (must become native)

Purpose: a full-size screenshot with the Claude desktop window silently removed, with nothing moving or flickering on screen. It exists because `SetWindowDisplayAffinity` works only on windows the calling process owns, so Claude's window cannot be excluded from another process.

Cost today: about 4 s cold (`Add-Type`), about 450 ms warm (`[ShotNoClaude]::Capture(out, 'claude')` in a persistent pwsh; DLL compiled on first run next to the script).

Steps:
1. `SetProcessDPIAware()`; `W,H = GetSystemMetrics(SM_CXSCREEN 0, SM_CYSCREEN 1)`. **Primary monitor only**, origin (0,0).
2. `EnumWindows`, which returns windows top to bottom in z-order. For each one, skip it if `!IsWindowVisible`, `IsIconic`, or `DwmGetWindowAttribute(DWMWA_CLOAKED 14) != 0`, or if its bounds are empty. Bounds = `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS 9)` (excludes the shadow); fall back to `GetWindowRect`.
3. Process name from `GetWindowThreadProcessId` → `Process.GetProcessById(pid).ProcessName`, cached per pid. If it equals `exclude` (default `claude`, case-insensitive), `clip = Union(clip, bounds)` (a **single bounding rectangle** around all Claude windows). Otherwise add the window to `keep`.
4. `clip ∩= (0,0,W,H)`.
5. `Graphics.CopyFromScreen` (GDI BitBlt) of the full primary screen into a 24 bpp bitmap.
6. If clip is not empty: `SetClip(clip)`; `Clear(Black)`.
   - Wallpaper: `SystemParametersInfo(SPI_GETDESKWALLPAPER 0x73, 520, buf)`; if the file exists, draw it in **"fill" mode** (scale `max(W/iw, H/ih)`, centred crop). The user's actual fit, tile, span and slideshow settings are ignored.
   - For `keep` in **reverse order (bottom to top)**: skip it if its extended bounds don't intersect the clip; `GetWindowRect` size → 24 bpp bitmap → `PrintWindow(h, hdc, PW_RENDERFULLCONTENT 2)` → draw the sub-rectangle `eb` (extended bounds, offset by the GetWindowRect origin) at `eb`, clipped to `clip`.
   - Windows above Claude are therefore repainted too, which keeps z-order correct.
7. Save the PNG. Returns `"{out} {W}x{H} hidden={clip|none}"`.

Known gaps to fix natively:
- Primary monitor only.
- Union rectangle instead of a region, so windows between two Claude windows get needlessly re-rendered.
- 24 bpp loses Win11 rounded corners: the corner pixels outside the rounded region come out black.
- PrintWindow is slow (10–80 ms per window, Chromium the worst) and can return black for some DirectComposition/GPU content.
- Progman/WorkerW (the desktop) is in `keep` and may overpaint the wallpaper with black or icons.
- The script would PrintWindow our own overlay windows if they intersect. They must be skipped (own PID, or `WS_EX_LAYERED|WS_EX_TRANSPARENT`).
- GDI BitBlt; no DDA.

---

## 7. Rust implementation guidance

### 7.1 Threading (target: no per-call thread hops beyond one channel send)

- **Input thread** (Win32 pump, `GetMessageW` or `MsgWaitForMultipleObjectsEx`): LL hooks + raw input. Hook callbacks touch only atomics (`AtomicBool suppress`, `AtomicU64 deadline_ns`, `AtomicU64 last_physical_ns`, bitsets for pressed keys and buttons as `[AtomicU64; 4]`) and push into a lock-free SPSC ring (e.g. `rtrb`, capacity 4096; full → fail open). Target: callback under 5 µs. Keep the 5 s re-hook rotation; it is cheap.
- **Coordinator**: the same thread can own the state machine (no mutex on the hot path). Expose `status()` through a `parking_lot::Mutex` or seqlock snapshot. Replace the 10 ms idle tick with a waitable timer set to the next deadline: lease expiry, 0.3 s user idle, 0.3 s pending settle.
- **Watchdog**: a 250 ms thread. Fail-open semantics stay identical: deadline `now+1s`, renewed only on positive proof. Use `try_lock` failure as a retry, not an emergency (§2.6 note).
- **Overlay thread**: owns every HWND; animation is driven by `DwmFlush()` or a high-resolution waitable timer at 60–120 Hz while visible and by blocking `GetMessage` while hidden. Commands arrive as posted `WM_APP` messages carrying a version number; acks go through a `Condvar` or oneshot. Monitor geometry is cached and refreshed only on `WM_DISPLAYCHANGE`, `WM_DPICHANGED` and `WM_SETTINGCHANGE` (create one hidden top-level window to receive them). That removes the per-tick `GetDisplays()`.
- **UIA thread**: one dedicated thread, `CoInitializeEx(COINIT_MULTITHREADED)` (UIA clients are recommended to be MTA). Used by the tree code; out of scope here, but `Snapshot` must be serialised on it.
- **Async runtime**: tokio current-thread for the MCP transport. The gate is a `tokio::sync::Mutex`, and waiters re-check `status()` every 100 ms, the same as today.

### 7.2 Border without flicker during capture (the user's request)

- Keep `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)` on every overlay window, and check it with `GetWindowDisplayAffinity`. On Windows 10 2004+ (build ≥19041) the affinity excludes the window from DXGI Desktop Duplication, Windows.Graphics.Capture and GDI BitBlt/PrintWindow of the screen DC. **Then do not hide the overlay at all during our own captures.** Keep the hide path only as a fallback when the affinity is unavailable (old builds, or when the call fails). Note: on builds before 2004, 0x11 behaves like `WDA_MONITOR` (the window shows up black), so check the build first.
- Do a one-time self-test at startup: show a 16×16 opaque magenta test layer with the affinity at a known spot, take a DDA capture, and check that the pixel isn't magenta. Record the result as `affinity_ok`.
- Keep the capture-pause semantics (release suppression during the capture) only on the fallback path. With `affinity_ok`, there is no visual pause, so no input release is needed and `begin_call` is not blocked.
- **Capture "flash" replacement**: after the frame is captured, run a short brightness pulse on the existing border windows: ramp `SourceConstantAlpha` up to 255 and cross-fade to a pre-rendered "bright" bitmap (colour lerped about 25–30% toward white, edge alpha ×1.15 capped at 255) over about 80 ms, hold for about 60 ms, then ease back over about 250 ms to the current breath value. The window never hides. Because of the affinity, the pulse never appears in the next capture, so there is no need to wait for it to finish before capturing again.
- Alpha-only updates: `UpdateLayeredWindow(hwnd, NULL, NULL, NULL, NULL, NULL, 0, &blend, ULW_ALPHA)` (`hdcSrc=NULL` is allowed when only the blend changes), or `UpdateLayeredWindowIndirect`. Never `SetLayeredWindowAttributes` (§3.4). Keep one persistent memory DC + DIB section per layer and per variant (normal, bright, pending colour). A bitmap swap is one ULW call of about 0.1–0.5 ms. Never rebuild windows for a colour change: pre-render both colours at build time.
- Render bitmaps with Rust loops/SIMD (for 2560×56×4 strips this takes microseconds), premultiplied BGRA, using exactly the formulas in §3.3. Build time for all layers should be well under 5 ms; that also removes the >1 s heartbeat risk on multi-4K setups.
- Reduce the window count: optionally one layered window per monitor edge as today (4 per monitor). A single full-monitor layered window would make DWM blend a mostly transparent full-screen surface, which costs GPU. Keep 4 strips.
- Re-assert `HWND_TOPMOST` with `SetWindowPos(SWP_NOMOVE|SWP_NOSIZE|SWP_NOACTIVATE)` on `EVENT_SYSTEM_FOREGROUND` (`SetWinEventHook`, out-of-context). Today it is asserted only at show time.

### 7.3 Fast capture

- **DXGI Desktop Duplication**, one persistent `IDXGIOutputDuplication` per output (D3D11 device per adapter). Copy into a CPU staging texture for the requested rect only (`CopySubresourceRegion`). `AcquireNextFrame(0)`: on `DXGI_ERROR_WAIT_TIMEOUT`, reuse the last frame (kept on the GPU or in staging). On `DXGI_ERROR_ACCESS_LOST` (UAC, lock, mode change), recreate. Multi-monitor and full-desktop captures composite several outputs into one virtual-desktop buffer (the Python never uses DDA for the full desktop). Handle rotation (`DXGI_OUTDUPL_DESC.Rotation`). Expected cost: about 2–8 ms per 1080p/1440p frame.
- **Windows.Graphics.Capture** (`IGraphicsCaptureItemInterop::CreateForWindow`) for "capture a single app window", including occluded windows. Set `IsCursorCaptureEnabled=false` and `IsBorderRequired=false` (Win11 22H2+, avoids the yellow border; needs the `graphicsCaptureWithoutBorder` capability or GraphicsCaptureAccess on Win11). Keep a session pool for hot windows.
- **GDI fallback** (VM/RDP, where DDA returns empty frames, issue #371): `BitBlt` from the screen DC **without** `CAPTUREBLT`, so the cursor doesn't flicker; affinity windows stay excluded either way. Keep the "degraded backend for the process" rule and the structural-only validity check (black frames are valid).
- Report `Screenshot Backend:` as `dxgi`, `wgc` or `gdi`. The model does not parse the name, but keep the line.
- Resize: `fast_image_resize` (SIMD; Lanczos3 for fidelity, or bilinear/box for speed) to the same `min(scale, 1920/w, 1080/h)` rule.
- Encode: PNG via `png` with `Compression::Fast` / `fdeflate` (about 5–15 ms at 1080p vs about 100 ms for zlib 6), or offer JPEG (`zune-jpeg`/`turbojpeg`, quality ~80) or WebP as an opt-in format. Keep PNG as the default for compatibility.
- Annotation drawing: `tiny-skia` (or direct pixel ops) on the BGRA buffer before encoding; random colours seeded per call. Draw the cursor marker only in annotated mode, matching today.

### 7.4 AI pointer (new: Codex computer-use style, white-gold, medium size)

Today there is only the 88 px orange halo following the real cursor at 20 Hz. Proposed replacement:

- A separate 48×48 (at 100% DPI; scale by the monitor DPI) layered click-through window with the affinity, `WS_EX_LAYERED|TRANSPARENT|TOPMOST|TOOLWINDOW|NOACTIVATE`.
- Art: a classic arrow of about 26–30 px tall at 100% DPI. Fill is a white→warm-ivory gradient (#FFFFFF → #FFF3D6); 1.5–2 px gold outline (#D4A24C, highlight #F2CF7A); soft drop shadow (black at 35% alpha, 2 px offset, 4 px blur); optionally a faint light-orange (#FFBE82) outer glow at 25% alpha so it matches the border. Hotspot at the arrow tip; draw it offset so the tip sits exactly on the cursor point.
- Motion: when the AI injects a move or click to (x,y), the pointer glides there with an ease-out curve over about 120–200 ms (frames timed by `DwmFlush`). Move the window with `SetWindowPos(SWP_NOSIZE|SWP_NOACTIVATE|SWP_NOZORDER)`, or ULW with only `pptDst` (no bitmap upload). Show a small click ripple: a gold ring growing 0→24 px over 250 ms, alpha 200→0, on clicks. Between AI actions, follow the real cursor position from the LL-hook move events via an atomic rather than polling.
- Hide it in `takeover_pending` (as the ring is today) and when the lease ends.

### 7.5 Native "skip Claude" capture (replaces shot-no-claude.ps1)

1. Capture the virtual desktop via DDA (§7.3). Our own overlays are already excluded by the affinity.
2. Enumerate top-level windows top to bottom: `EnumWindows`, filtered by visible, not iconic, `DWMWA_CLOAKED == 0`, non-empty `DWMWA_EXTENDED_FRAME_BOUNDS`. Get the process name via `QueryFullProcessImageNameW` (cache by pid and creation time). **Skip our own PID.** Build an **`HRGN` or rect list** (not a union) of the windows to exclude (`exclude` parameter, default `claude`; also allow an HWND list).
3. If the region is empty → done (about 5 ms total).
4. Fill the region from the bottom of the stack:
   - Desktop background: `IDesktopWallpaper::GetWallpaper(monitorId)` + `GetPosition()` per monitor (honour fill/fit/stretch/tile/center/span; `GetBackgroundColor` for letterboxing). Cache the decoded wallpaper (WIC) across calls and invalidate on `WM_SETTINGCHANGE`/`SPI_SETDESKWALLPAPER`.
   - Better still, when possible: capture the `Progman`/`WorkerW` desktop window with WGC, which includes desktop icons.
   - For each kept window intersecting the region, bottom to top, prefer **WGC per-window capture** (DWM's redirection surface holds the full window even when occluded; about 2–5 ms on a warm session, correct for GPU/Chromium content, keeps per-pixel alpha so rounded corners blend correctly). Fall back to `PrintWindow(PW_RENDERFULLCONTENT=2)` into a 32 bpp DIB. Composite only the clipped part, with alpha so Win11 rounded corners come out right.
   - Parallelise per-window captures on a small pool. Skip windows whose rect lies fully under an already-filled opaque area above the region.
5. Encode (§7.3). Target: 20–40 ms warm with WGC, versus 450 ms today. Also support full virtual-desktop and multi-monitor captures, not just the primary monitor.

### 7.6 Slow spots in the Python control path (and their fix)

| Python | Cost | Rust fix |
|---|---|---|
| `_monitor_rects()` → `GetDisplays()` every 50 ms tick while active | ms per tick (EnumDisplayDevices/Settings) | cache; refresh on WM_DISPLAYCHANGE |
| `_push_bitmap` re-uploads full DIBs for 4N+1 layers every tick (breathing) | GDI alloc + memcpy + ULW ×(4N+1) at 20 Hz | ULW alpha-only with `hdcSrc=NULL`; persistent DCs |
| Pure-Python bitmap render + premultiply (`premultiplied_bgra`, `_edge_bitmap` corner `draw.point` loops, 88² cursor loop) on first activation **and on every ai↔pending switch** | ~0.2–1 s; can stall the heartbeat past 1 s and trip fail-open | pre-render both colour sets in µs; no rebuild on colour change |
| Hide → capture → show all layers for each screenshot | 2 indicator round trips (~0–100 ms) + visible flicker + input release | affinity, no hide; brightness pulse |
| First tool call of a lease waits synchronously for the overlay build ack (to_thread hop + build) | 50–500 ms | pre-create windows hidden at startup; show = `ShowWindow` ×N (<1 ms) |
| Cursor halo polled at 20 Hz | laggy | hook-driven / DwmFlush-synced position |
| `asyncio.to_thread(begin_call)` per call | thread hop ~0.1–1 ms | direct call (no blocking on the fast path) |
| Global `_call_lock` polled at 100 ms | adds up to 100 ms of latency for queued calls during user takeover checks | `Notify`-based wakeup + state watch channel |
| Input methods (service.py, adjacent): `uia.Click` default `waitTime=0.5` s; type `clear` sleeps 0.5 s; per-char `SendKeys(interval=0.04, waitTime=0.05)`; drag sleeps 0.5 s first; multi_select sleeps 0.5 s per click; move is up to 80 steps × 3 ms | dominates tool latency (0.5–several s) | SendInput batches; no fixed post-waits (or ≤10–20 ms, configurable); `KEYEVENTF_UNICODE` bulk typing; keep a checkpoint between steps (cheap atomic check) |
| `PIL.save(PNG)` at zlib 6 | ~50–150 ms at 1080p | fdeflate fast PNG / JPEG |
| `mss` GDI for the full desktop (DDA only for single-output regions) | 20–60 ms + copies | DDA multi-output |
| `controller.start()` raises if the desktop is not interactive → the server dies | robustness | start `unavailable`, recover in the watchdog |
| `wait_seconds` uses 10 s while the cooldown is 0.3 s | wrong hint | compute from the real cooldown constant (make it configurable, default 0.3 s) |

### 7.7 Behaviour to preserve exactly

- Every tool except `ControlStatus` is gated and serialised. The lease holds for 15 s after the last call. Cooldowns are 0.3 s (user idle) and 0.3 s (pending settle). Takeover thresholds are 120 px / 120 raw units (configurable 40..2000).
- Force-stop key **Esc** (alone) and takeover chord **Ctrl+Alt+Shift+Backspace**; their keys stay swallowed until released.
- Injected input passes the hooks (`LLMHF_INJECTED`/`LLKHF_INJECTED`). Raw input ignores `hDevice==NULL` and absolute moves.
- Physical input is swallowed only while `suppress && now <= deadline`, and the deadline is renewed only by a healthy watchdog every 250 ms. Any fault fails open.
- Ledger semantics: record before inject, no injected up if the user's physical down was delivered, and `enable()` refuses while holds remain.
- Error JSON codes, notification events and wording (§2.4, §2.8). Snapshot/Screenshot text lines (§5.3).
