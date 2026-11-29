# wm-input — notes

## Implemented
- `SendInput` batching, one call per logical step, every event stamped with `dwExtraInfo = INJECT_TAG` ("WMCP").
- Pointer: `move_to`, `click` (move + optional modifier downs + N×(down,up) + modifier ups in ONE batch, so double/triple clicks share position and consecutive timestamps), `scroll` (N `WHEEL`/`HWHEEL` events in one batch, optional move first), `drag` (hold `mouse:left` via `gate.hold_begin`, ease-in-out interpolated `MOVE|ABSOLUTE|VIRTUALDESK` steps every ~8 ms, default 40 ms, gate checkpoint per step, button released on any error/preemption).
- All pointer targets validated against the virtual screen (reject with the spec message, never clamp). `gate.pointer(..)` is called for move/click/drag/scroll.
- Keyboard: `type_text` (KEYEVENTF_UNICODE, ≤ 64 chars per batch with a checkpoint between batches, astral chars as surrogate pairs, `\n` → VK_RETURN, `\t` → VK_TAB, `\r` dropped), `press_keys` (chord parser with the alias list in the doc comment, case-insensitive, EXTENDEDKEY only for genuinely extended keys: arrows, home/end, pgup/pgdn, ins/del, right ctrl/alt, numpad divide, numlock, apps, win, printscreen...), `parse_keys`.
- Clipboard (`clipboard::get_text/set_text`): `OpenClipboard` retry 10×5 ms. `paste_text` sets the clipboard, sends Ctrl+V, and restores the previous content on a background thread 400 ms later only if the clipboard still holds our text (restore guard).

## Public items added to the contract
`INJECT_TAG`, `TYPE_BATCH_CHARS`, `normalize(p, v)`, `drag_path(from, to, ms)`, `clipboard::flush_pending_restore()`, `clipboard::describe()` (text + format count, used to prove restore).

## Measured (release, `cargo run -p wm-input --release --example bench`, this desktop, warm medians)
| Operation | Time |
|---|---|
| click (3 events) | 5.7 ms |
| move_to (1 event) | 0.82 ms |
| press_keys "end" | 1.9 ms |
| scroll ×3 | 3.1 ms |
| double click | 26 ms call (includes first-batch cost) |
| drag 40 ms default | 47 ms |
| type 100 ASCII chars (200 events) | 140–300 ms, median 160 ms |
| paste_text (any length) | 14.6 ms, visible 37 ms |
| clipboard get | 0.002 ms |
| parse_keys | 0.6 µs |

`SendInput` itself costs ~0.8 ms **per event** on this machine (a single 1-event move is 0.82 ms). That is the synchronous low-level-hook round trip of other processes on the desktop (IME / tools with WH_KEYBOARD_LL / WH_MOUSE_LL), not our code; it is why "type 100 chars" misses the 10 ms target here. Recommendation for the server: for text longer than ~40 chars use `paste_text` (constant ~15 ms) unless the caller needs real key events.

## Verified live (all PASS)
The bench creates its own topmost Win32 window with a multi-line EDIT, clicks into it (after checking `WindowFromPoint` hits our EDIT), and uses a gate that refuses to inject unless our window is foreground:
mixed ASCII + Chinese + emoji (surrogates, skin-tone modifier) + `\n` + `\t` read back exactly with `GetWindowTextW`; ctrl+a + replacement; ctrl+end / shift+home / shift+left×3 selections via `EM_GETSEL` (extended-key flags correct); 100-char typing ×5; paste_text + clipboard restored to the original state; wheel down/up 5 (first visible line 0 → 15 → 3); double click selects a word (`EM_GETSEL` (6,11), double-click time 500 ms); drag selects "alpha beta" (0,10); gate refusal; window destroyed, cursor restored. PNGs: `target-wm-input/input-typed.png`, `input-drag.png`.

## Limitations
- Per-event SendInput latency is environment-bound (see above).
- UIPI: input to elevated windows fails with a clear error (`SendInput injected n/m events ...`).
- Classic EDIT has no Ctrl+A; the bench window emulates it like apps do.
