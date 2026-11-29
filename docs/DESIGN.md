# Rust Windows MCP — design

Goal: rewrite the user's patched Python Windows MCP (`docs/spec-tools.md`, `docs/spec-control.md`) in Rust.
Every action should take milliseconds: a few ms to a few tens of ms, where the old server took hundreds of ms to seconds.
Keep what the model and the user rely on, drop what only papered over Python problems, and add the features the user asked for.

All coordinates are **physical virtual-desktop pixels**. The process is per-monitor DPI aware v2 (`wm_core::win::init_process()`).

## 1. Workspace

| Crate | Path | Role | Depends on |
|---|---|---|---|
| `wm-core` | crates/core | geometry, monitors, top-level windows (Win32, z-order), process names, fuzzy match, `Gate` trait, text cleanup, env helpers | — |
| `wm-capture` | crates/capture | DXGI Desktop Duplication (persistent, multi-output), GDI fallback, single-window capture (WGC / PrintWindow / DDA crop), "hide these windows" composite, SIMD resize, PNG/JPEG encode, annotation drawing | core |
| `wm-input` | crates/input | `SendInput` batches: mouse, wheel, drag, Unicode typing, key chords; key-name parser; all through `&dyn Gate` | core |
| `wm-control` | crates/control | control lease state machine, LL hooks + raw input, watchdog, input ledger, **overlay**: orange border with effects, capture pulse, white-gold AI arrow with glide animation | core, input |
| `wm-uia` | crates/uia | UI Automation: fast snapshot (subtree CacheRequest per window, parallel MTA), element ids, tree text, pattern actions, focused element, text reading, browser tabs/address bar, WaitFor helpers | core |
| `wm-sys` | crates/sys | app index + launch (AppsFolder, ShellExecute), window ops (switch/resize/dock/close), PowerShell (warm standby), persistent terminal sessions, file system, processes, registry, clipboard | core |
| `winmcp` (bin) | crates/server | MCP JSON-RPC over stdio, tool schemas, gate wiring, notifications, response formatting | all |

Build: `cargo build --release` → `target/release/winmcp.exe`. No async runtime: plain threads and channels (crossbeam). Startup must stay under 50 ms to the `initialize` reply. UIA, DXGI and the overlay initialise lazily or in the background.

## 2. Keep / merge / drop (取其精华，去其糟粕)

**Keep (behaviour and wording the model relies on)**
- Snapshot text tree (`desktop` → `window "..."` → elements with `(x,y) type "name"  [action: …]` meta). Ids now appear explicitly: `[#12] (x,y) button "Save"`.
- Coordinates-or-id targeting for Click/Type/Scroll/Move; off-screen coordinates are rejected, not clamped.
- Screenshot metadata lines (`Cursor Position`, `Screenshot Size` / `Original Size` + `Coordinate Scale` sentence, `Visible Displays`, `Screenshot Region`, `Screenshot Backend`). The image is capped at 1920×1080 (env `WINMCP_MAX_IMAGE`, default `1920x1080`).
- The control lease: border visible while the AI acts, 15 s lease hold, physical input swallowed while armed, takeover by moving the mouse 120 px / 120 raw units, by Esc, or by Ctrl+Alt+Shift+Backspace, 0.3 s cooldowns, error JSON codes, `notifications/message` events `USER_CONTROL` / `AI_CONTROL_AVAILABLE`, fail-open watchdog, input ledger.
- Patches worth keeping: MOVE|ABSOLUTE|VIRTUALDESK mouse events; the UIA cycle cut by RuntimeId; private-use glyph stripping; foreground retry; tree element budget (`WINMCP_MAX_ELEMENTS`, default 500); process exclusion list (`WINMCP_EXCLUDE_PROCESSES`); the clipboard restore guard; the PowerShell environment merge from the registry; CREATE_NO_WINDOW.

**Merge**
- MultiSelect + MultiEdit → `Actions` (a batch of steps in one call; the biggest win for the model's turn count).
- DisplayInventory + ControlStatus → `Control action=status` (does not take the lease).
- Scrape (DOM mode) → `Browser action=read`. Launch / launch_executable → `App launch` with `name` or `path`+`args`.

**Drop**
- Telemetry, HTTP/SSE transport, OAuth, auth keys, config TOML server sections.
- Fixed 0.5 s sleeps everywhere; per-character typing at 40 ms; per-node cross-process cache requests; hiding the border to take a screenshot; per-tick monitor enumeration; Python bitmap loops.
- Scrape's HTTP fetch plus LLM sampling (Claude has WebFetch), Notification (rare; PowerShell can do it), virtual-desktop internal COM (fragile build-specific IIDs; we only report the window list on the current desktop via `DWMWA_CLOAKED`).
- Known bugs: random scroll "centres", localized control-type names (now English from ControlType ids), `element_enabled == element_exists`, CPU% always 0, empty result for Scroll without loc, stderr dropped when stdout non-empty, stale `wait_seconds` (10 s vs the real 0.3 s cooldown), Screenshot wiping the element map.

**New (user requests)**
- Silent screenshot that skips the Claude window (`Screenshot hide=["claude"]`, the default). Its area is repainted from the windows and wallpaper behind it, with nothing moving on screen.
- Single-app screenshot (`Screenshot window="Chrome"`), which works when the app is covered by other windows.
- Browser control (`Browser`): open / navigate / back / forward / reload / new_tab / close_tab / tabs / switch_tab / read page text.
- Terminal control (`Terminal`): persistent hidden PowerShell sessions (state survives between calls), plus typing into and reading visible terminal windows through UIA.
- UIA pattern actions (`Element`): invoke, toggle, expand, collapse, select, set_value, focus, scroll_into_view, get. These work without moving the mouse and in background windows.
- The `Control dock` / `undock` workflow: dock the Claude window to the right of the work area (768 physical px wide, the app minimum) so the user can watch, then maximise it again.
- Visuals: an orange border with subtle effects and no text; a brightness pulse on capture with no flicker; a fast, smooth white-gold AI arrow (described below).

## 3. Visual spec (wm-control overlay)

Everything is `WS_POPUP` + `WS_EX_LAYERED|TRANSPARENT|TOPMOST|TOOLWINDOW|NOACTIVATE` and uses `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`, verified once at startup with a DDA self-test. The overlay is **never hidden for our own captures**, and nothing ever shows text.

**Border**: 4 strips per monitor (`rcMonitor`), depth `B = round(48 × scale)` px (60 px at 125 %).
- Base glow: colour `#FFBE82` (pending: `#D97757`). Alpha at depth d is `240·(1−d/(B−1))^1.4`. Corners are rounded with a 14 px (×scale) radius on the inner edge of the glow, using a smooth distance field rather than Chebyshev squares.
- Effects, all subtle:
  - Breathing: a 3.2 s cosine on global opacity between 0.62 and 1.0.
  - Sheen: a soft brighter band, about 18 % of the perimeter long, with its colour lerped 35 % toward `#FFF4E6`. It travels clockwise around each monitor's perimeter in 7 s.
  - A 1 px brighter inner line at the very edge (`#FFD9B3`, alpha 200).
- Rendering: premultiplied BGRA into persistent DIB sections, pushed with `UpdateLayeredWindow`. The animation runs at the monitor refresh rate (`DwmFlush`), capped at 60 fps, only while visible. When hidden, the thread blocks on `GetMessage`. Pre-render the static glow per strip once; per frame, composite only the sheen (cheap row/column ops). Budget: under 1.5 ms CPU per frame for 1080p and under 3 ms for 4K.
- **Capture pulse** (replaces the old flash): on every capture, the glow ramps to `+45 %` brightness (lerp toward `#FFF1E0`, alpha ×1.25 capped at 255) over 70 ms, holds for 40 ms, then eases back over 260 ms (ease-out cubic). The border never disappears. Calling it again during a pulse restarts it from the current level.
- State colours: AI active is `#FFBE82`. Takeover pending is `#D97757`, a cross-fade of 120 ms with no window rebuild. Leaving the lease fades out over 180 ms, then hides.

**AI arrow** (Codex computer-use style):
- Layered window of 64×64 × scale. The arrow is a tail-less arrowhead (a dart symmetric about the classic pointer axis, wings 21 px × scale from the tip, notch on the axis) with 2 px × scale rounded corners; the polygon is shifted inwards so the rounded tip's apex sits exactly on the hotspot. The hotspot is left of centre, at (28, 14) × scale, leaving room for the largest tilt.
- **Head tilt.** The arrow turns around its tip. While gliding the target tilt is `0.90 rad · tanh(vx / 1100 px/s)` (up to about 52°, clockwise when moving right), and at rest an idle sway of ±0.02 rad plus a nod of 0.30 rad every 4.2 s. A critically damped spring (ω = 10/s, no overshoot, about 0.45 s to settle) follows that target. Rotated sprites are cached per 0.5° step, rendered on a helper thread so the overlay thread keeps its heartbeat; a frame whose step changed uploads bitmap and position in one `UpdateLayeredWindowIndirect` call.
- **System pointer.** While the AI arrow is shown the system pointer is hidden (every standard cursor swapped for a transparent one with `SetSystemCursor`), so the user sees one pointer, and `SPI_SETCURSORS` reloads the user's scheme on takeover, lease end, fail-open, shutdown and overlay exit. A guard process (`winmcp --cursor-guard <pid>`, broken away from the host's job when allowed) waits for the server to exit and reloads the scheme if the server's named marker event says it died with the pointer hidden, so a killed server never leaves the pointer invisible and an idle one never undoes another server's hiding. Measured: hidden during a lease, visible after release, and visible again about 50 ms after the server was killed. `WINMCP_HIDE_CURSOR=0` turns this off.
- Fill is a vertical gradient from `#FFFFFF` to `#FFF2D2`. The outline is 1.6 px × scale gold `#C9973A`, with a 1 px highlight `#F6D58A` on the upper-left inner side. Drop shadow: black, 32 % alpha, offset (1.5, 2.5), blur 3 px. A faint `#FFBE82` outer glow at 22 %. Anti-aliased (analytic coverage or 4×4 supersampling, pre-rendered once per DPI).
- Motion has two speeds (`render::CursorSpeed`, env `WINMCP_CURSOR_SPEED`, switchable with `Control` `action=cursor_speed`). **normal** (default) is smooth and easy to follow: duration = `clamp(220 + 0.12·dist_px, 260, 520)` ms on an ease-in-out cubic (Hermite with zero end tangents), so the arrow starts and stops gently and peaks at 1.5× its average speed; the path bows sideways by `min(0.10·dist, 70 px) · sin(π·e(s))` (upwards, or left for vertical moves), which leaves both end velocities untouched; each target already waiting in the queue divides the next glide's time by one more (minimum 120 ms), so the arrow never trails far behind real input. Measured on 60 Hz with tilt and bow: a 1,000 px move took 333 ms over 21 frames, gaps 16.76 ms median and 17.87 ms max. **instant** skips the glide and puts the arrow on the target on the next frame. Real input never waits for the arrow in either mode. Frames are paced by `DwmFlush` (60 Hz+). When the tilt step is unchanged the window only moves with `SetWindowPos(SWP_NOSIZE|SWP_NOACTIVATE|SWP_NOZORDER|SWP_NOREDRAW)`, with no bitmap upload. A new target mid-flight retargets from the current position and velocity, never jumping.
- On click, a ring grows 0 → 22 px × scale over 220 ms with alpha 180 → 0, in gold `#E8B65A`. Double click shows two rings 90 ms apart. Drag leaves no ring; the arrow follows the drag path.
- The arrow is purely visual and asynchronous: input is injected immediately and the animation never delays a tool. It appears at the first AI pointer action of a lease (starting from the real cursor position), stays at the last AI position, hides in `takeover_pending` and fades out when the lease ends.

## 4. Speed targets (warm, 1920×1080)

| Operation | Target |
|---|---|
| Control status | < 0.1 ms |
| Screenshot full desktop, PNG fast | ≤ 25 ms (capture 3–8, encode ≤ 15) |
| Screenshot hide Claude | ≤ 40 ms |
| Screenshot single window | ≤ 30 ms (DDA crop when unoccluded; WGC otherwise) |
| Snapshot (foreground app + taskbar) | ≤ 60 ms typical, Chrome page ≤ 150 ms |
| Click / Move / Scroll / Shortcut | ≤ 3 ms + optional settle |
| Type 100 chars | ≤ 10 ms |
| App switch / resize / dock | ≤ 15 ms |
| App launch (to window shown) | dominated by the app itself; our overhead ≤ 20 ms |
| PowerShell (warm standby) | command time + ≤ 20 ms |
| Terminal session run | command time + ≤ 5 ms |
| Registry / Process list / Clipboard | ≤ 10 ms |

Each tool result ends with a footer line: `[winmcp 4.2 ms]`.

## 5. Concurrency model (server)

- Reader thread: parses JSON-RPC lines and dispatches.
- **Desktop tools** take the lease and run one at a time on the desktop worker thread, in order: Screenshot, Snapshot, Click, Type, Scroll, Move, Shortcut, Actions, Element, App, Browser, WaitFor, and Terminal send/read.
- **System tools** do not take the lease, show no border and run concurrently on a small pool: Control status, PowerShell, Terminal run, FileSystem, Clipboard, Process, Registry, Wait.
- Writer: a single mutex-guarded stdout, one JSON object per line.

## 6. Tool list

The live schemas are returned by `tools/list` and defined in [`crates/server/src/tools.rs`](../crates/server/src/tools.rs). Names: `Control, Screenshot, Snapshot, Click, Type, Scroll, Move, Shortcut, Actions, Element, WaitFor, Wait, App, Browser, Terminal, PowerShell, FileSystem, Clipboard, Process, Registry`.
