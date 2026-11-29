# wm-uia — notes

UI Automation for the Rust Windows MCP: snapshot tree with explicit ids, element map, pattern actions, focus, find, text reading and browser helpers. The public contract in `src/lib.rs` is unchanged; additions are listed at the end.

## Implemented

- **Threads / COM.** An elastic pool of persistent MTA threads (`com.rs`) starts with 6 workers and grows to at most 48 when a job arrives and no worker is idle, so a stuck provider can never starve or deadlock the others. There is one `CUIAutomation8` client (falling back to `CUIAutomation`), created lazily on a worker, with `IUIAutomation2` connection and transaction timeouts of 1500 ms. Every COM call runs on a pool thread, and the caller's thread is never CoInitialized. `Mta<T>` is the Send/Sync wrapper for UIA pointers that are only touched on those threads.
- **Hung windows.** Before any UIA call, `SendMessageTimeout(WM_NULL, SMTO_ABORTIFHUNG, 250 ms)` probes the window. A hung app is reported in `failed_windows` ("not responding") after 250 ms. Without the probe, UIA waits the full 1.5 s timeout.
- **Snapshot.** Each target window gets one `ElementFromHandleBuildCache` call with `TreeScope_Subtree` and `AutomationElementMode_Full` (live references kept for act()). The tree filter is `ControlView AND (IsOffscreen=false OR ControlType∈{Edit,ListItem})`, which drops offscreen nodes that the classifier would discard anyway. Set `WINMCP_UIA_FILTER=control` to use plain ControlView. The cached tree is walked in-process (`GetCachedChildren`) into a COM-free arena (`RawNode`). Pattern properties are read per control type only. Windows run in parallel (one job each), and the overall deadline is timeout + 700 ms.
- **Taskbar.** For `Shell_TrayWnd` / `Shell_SecondaryTrayWnd`, the visible `Windows.UI.Composition.DesktopWindowContentBridge` child is read instead. It holds the same 15 elements, and the legacy ReBar/tray children cost about 15 ms extra (taskbar went from 30 ms to 14 ms).
- **Classification** (`model.rs`, spec §3.4) is pure Rust and unit-tested:
  - Visibility: area > 0 and not offscreen, except edits, and list items in browsers. Disabled elements are dropped.
  - Interactive and scrollable rules follow §3.4. The MSAA role check is dropped; LegacyIAccessible is no longer fetched.
  - Named structural parents: pane, group, custom, tool bar, tab, menu bar, menu, list, tree, data grid, table, app bar and child windows.
  - The DOM corrections are applied.
  - The cycle cut by RuntimeId happens during the arena walk. Limits: 30 000 nodes, depth 400.
- **Output changes.**
  - English type names come from ControlType ids.
  - An `[#N]` id precedes every interactive or scrollable line, in render (preorder) order.
  - Centres are the true centre of element ∩ window ∩ screen (∩ region). Zero-size boxes are skipped.
  - Elements can nest children: a document shows its links, a tab item its close button.
  - Browser chrome (tabs, address bar, toolbar) and the page's interactive elements are both in the normal tree.
  - Meta: `[focused] [password] [value:"…"] [range:a-b] [toggle:on|off] [state:…] [selected] [shortcut:…] [v:%] [h:%]`. A value equal to the name is not repeated.
  - Leaf edit cells of list/data/tree items are folded into `[cells: a | b]` (Explorer details view: 132 → 67 lines).
  - Scroll bars and their line/page buttons are dropped (noise; the container reports `[v:%]`).
  - Bidi marks (U+200E/F…) and CRs are normalised.
- **Modal dialogs.** A visible child window with `Window.IsModal` replaces the rest of that window: `window "Save As (modal)"`.
- **Budget.** `max_elements`, or `WINMCP_MAX_ELEMENTS` / `WINDOWS_MCP_MAX_TREE_ELEMENTS` when 0 (default 500), is applied in render order. Groups left empty are pruned, and the truncation note follows §3.7.
- **Default window set** (`targets.rs`, all Win32, about 1.3 ms):
  - The foreground window, then visible uncloaked non-app top-level windows (taskbar, popups, menus) in z-order. Junk classes (IME, tooltips, CoreWindow…) and empty or offscreen rects are dropped.
  - Desktop (Progman) is included only when nothing is focused. An excluded foreground app still counts as focused.
  - `WINMCP_EXCLUDE_PROCESSES` / `WINDOWS_MCP_EXCLUDE_PROCESSES` are applied before any UIA call.
  - With `region`, windows are tested by their DWM frame, so Claude's invisible maximised border no longer pulls it in. App windows that intersect the region are added.
  - Empty non-primary windows are omitted.
- **DOM mode.** The target is the foreground browser, else the topmost visible browser. The output is the page Document subtree: interactive elements plus `text "…"` nodes, skipping text already carried by an element's name.
- **Element map.** id → (cached live element, rect, RuntimeId). `act()` uses the cached reference. If that is dead (UIA_E_ELEMENTNOTAVAILABLE / RPC disconnected), it re-acquires the element with `ElementFromPoint` at the centre and a RuntimeId match, else `FindFirst` by RuntimeId in the window, then retries once.
- **act().**
  - Get: type, class, framework, pid, rect, states, range, scroll, help, supported patterns, and text (TextPattern ≤ 4000 chars, else value).
  - Invoke falls back to Toggle, then SelectionItem, then ExpandCollapse, then LegacyIAccessible.DoDefaultAction.
  - Also: Toggle (reports the expected new state), Expand/Collapse, Select/AddToSelection, SetValue (Value, or RangeValue for numbers; refuses read-only), SetRange (range-checked), SetFocus, ScrollIntoView.
- **find().** One `FindAllBuildCache(TreeScope_Subtree)` with `ControlView AND (Name|AutomationId|Value contains text, ignore case)`. Results reuse the snapshot id when the RuntimeId matches; otherwise they are appended to the map with new ids, so act() works on them.
- **focused().** `GetFocusedElementBuildCache`. The id comes from the map when known, else 0.
- **window_text().** Up to 8 visible TextPattern elements (`DocumentRange.GetText`; full text when `tail`). Trailing spaces, U+FFFC and blank-line runs are tidied. The fallback concatenates Text names and Edit/Document values from an onscreen subtree cache. Head or tail clipping uses an ellipsis.
- **Browser helpers.**
  - `browser_tabs`: TabItems outside the page document rect, in strip order, 0-based.
  - `select_tab`: SelectionItem, then Invoke, then DoDefaultAction. If none works, it returns an error that gives the centre to click.
  - `browser_url`: the document Value when it holds a URL (Chromium gives the full URL), else the address edit (`urlbar-input` / name containing "address" / first chrome edit with a value).
  - `page_text`: document TextPattern text, or subtree text, wrapped in `Reached top|Scroll up to see more` … `Reached bottom|Scroll down to see more`.

## Measured (release build, warm, medians, this desktop: 1920×1080 @125 %)

| Operation | Result | Python (spec §9) |
|---|---|---|
| `Uia::new` | 0.2 ms; first call including client creation 33–42 ms | |
| Default snapshot (Claude foreground + taskbar, parallel) | **62–64 ms**, 114 elements | 0.5–5 s |
| Taskbar alone | **14–15 ms** (29 nodes) | |
| Claude (Electron) alone | 59–72 ms (290 nodes; cache build is 57–65 ms of it) | |
| Notepad (WinUI, opened by bench) | **34–39 ms** | |
| Notepad with the File menu open (default set) | 70 ms; the menu popup items render inside the Notepad window | |
| Explorer details view (opened by bench) | 135–145 ms (182 nodes; DirectUI provider bound) | |
| Edge window (chrome + example.com) | **62–84 ms**; DOM mode 50–77 ms | |
| Chrome window (chrome + example.com) | **23 ms**; DOM 23 ms | |
| Windows Terminal (opened by bench) | snapshot 36 ms | |
| `act` Get | 0.6–1.1 ms | |
| `act` Focus | 0.01–4 ms | |
| `act` SetValue (Chromium edit) | 2.5–7.7 ms | |
| `act` Toggle | 2.6–5 ms | |
| `act` Invoke | 3.4–5 ms | |
| `act` Select (Explorer item) | 1.4–1.6 ms | |
| `act` Expand (WinUI menu) | 30–68 ms (provider animates synchronously) | |
| `focused()` | 1.4–1.8 ms | |
| `find()` | Claude 39–55 ms, Notepad 27–35, Edge 40–53, Chrome 23, Explorer 98–106 ms | |
| `window_text` | Notepad 31–39 ms; Windows Terminal tail 26 ms | |
| `page_text` | Edge 22–29 ms, Chrome 14–16 ms | |
| `browser_tabs` / `browser_url` | Edge 53–58 / 35–80 ms; Chrome 19 / 19 ms | |
| `select_tab` (includes the tab lookup) | Edge 122–152 ms, Chrome 48 ms | |
| Hung window (own child process, UI thread asleep) | snapshot, find and default set all return in **250 ms** with "not responding" (1.5 s without the probe) | |

Cost analysis (`bench exp` / `exp2`): the provider-side cache build dominates (≥ 90 %), and the in-process walk plus classification is < 5 ms. The property count matters little: 3 versus 23 properties is about 45 versus 55 ms on Claude. Mode None is only 5–10 % faster than Full. Name-only find is only about 15 % cheaper than the 3-way OR.

## Verified live (`cargo run -p wm-uia --release --example bench -- <mode>`)

- **default**: Claude window (read only) and taskbar. The tree text was checked for readability. Targets:
  - The default set is [Claude, Taskbar].
  - `WINMCP_EXCLUDE_PROCESSES=Claude.exe` removes Claude before any UIA call.
- **notepad** (opened by the bench; read only, because it restores the user's session tabs):
  - Snapshot, Get with real newlines, window_text, find, Focus.
  - Expand the File menu, snapshot it (popup items appear), Collapse.
- **explorer** (opened by the bench): tree with folded cells; find "Cargo"; Select an item.
- **edge** / **chrome** (`--new-window https://example.com` plus a local `data:` form tab, opened by the bench):
  - Chrome + page tree; DOM tree with text nodes.
  - Tabs, url, page_text, select_tab.
  - SetValue on the input, read back with Get; Toggle the checkbox.
  - Invoke "Go", which ran the page's onclick: the tab title became "clicked typed by uia".
- **term**: opens its own console (Windows Terminal is the default host); window_text tail returns the prompt and output.
- **region**: only taskbar elements inside the rect; Claude is not touched.
- **hung**: as in the table.
- All windows the bench opened were closed by HWND (WM_CLOSE), and `bench list` confirmed none was left. Claude was never clicked or typed into.

## Known limitations

- **Speed targets.** The ≤ 60 ms foreground + taskbar target is met for light apps (Notepad 35–39 ms) and is borderline for Claude (Electron, 62–64 ms), which is bound by the Chromium/Electron provider. Explorer's DirectUI view costs about 140 ms. The find() ≤ 20 ms target is met only for light trees (Chrome 23 ms); find costs about the same as one provider-side traversal of the window.
- `SnapshotOpts::words` is accepted but ignored (no word boxes).
- Firefox is not installed here: its tab and url paths (TabItem / `urlbar-input`) are untested, and there is no IA2 fallback.
- The cycle cut by RuntimeId was not exercised live (no cyclic provider was available).
- Edge sometimes appends a hover-card " - 内存使用率 - N MB" to tab names; this is passed through as is.
- Elements found by `find()` get ids appended after the snapshot's ids. Those ids are valid until the next snapshot.
- The bench's `notepad` mode deliberately does no SetValue: Windows 11 Notepad reopens the user's last session tabs. An early run did SetValue on such a tab. The text was restored, and Notepad re-read the unmodified file from disk on the next launch; the disk file was never written. Modification checks are done on the browser `data:` form page instead.

## Public items added to the contract

- `pub struct WindowTiming { hwnd, name, process, ms, cache_ms, nodes, elements, error }` and `Uia::last_timings() -> Vec<WindowTiming>`: per-window timings of the latest snapshot.
- `pub mod model`: pure classification and rendering, with `type_name`, `action_for` and `ct::*` ids.
- `pub mod targets`: `default_targets`, `explicit_targets`, `Target`, `excluded_processes`, `display_name`.
- `#[doc(hidden)] pub fn bench_cache(...)`: hook used by the bench.
