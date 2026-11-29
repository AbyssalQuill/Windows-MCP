# wm-sys — notes

All contract signatures in `src/lib.rs` are unchanged; each `pub mod` now lives in its own file (`apps.rs`, `shell.rs`, `terminal.rs`, `fs.rs`, `process.rs`, `registry.rs`). Private helpers: `env.rs` (registry env merge), `job.rs` (job objects).

## Public items added
- `wm_sys::is_elevated()`
- `apps::warm_up()` builds the app index in the background. `apps::find_app(name) -> Option<AppEntry>` does a fuzzy match on the display name and also on an alias taken from the id, so `"notepad"` finds the localized `记事本` (`Microsoft.WindowsNotepad_…!App` → "Windows Notepad").
- `shell::format_result(stdout, stderr, code)` produces the PowerShell tool text. Stderr is kept even when stdout is non-empty, and the elevation HINT is added on "Access is denied".
- `terminal::warm_up()` pre-spawns one session host. `terminal::wait_ready(session, ms)` is used by the bench.

## Implemented
- **apps**: native `shell:AppsFolder` enumeration (`SHGetKnownFolderItem` → `BindToHandler(BHID_EnumItems)` → `IEnumShellItems`; name = `SIGDN_NORMALDISPLAY`, id = `SIGDN_PARENTRELATIVEPARSING` = AUMID or path). The index is cached in memory and refreshed in the background after 5 min; a lookup miss triggers a rebuild if the index is older than 10 s.
  - Launch: packaged AUMIDs go through `IApplicationActivationManager::ActivateApplication`, which returns a pid. Anything else uses `ShellExecuteExW("shell:AppsFolder\<id>")`. A `path` to an `.exe` is started with CreateProcess and null stdio (it never inherits the MCP pipes); other files use ShellExecuteEx.
  - Window detection: EnumWindows every 10 ms for a new visible, uncloaked window that matches the pid, the exe stem, or a fuzzy title/process match against the query, display name or alias. A single-instance app that reuses its window is caught when a matching window becomes foreground. The new window is then brought to the front.
  - switch_to: restores if minimized, tries SetForegroundWindow with the AttachThreadInput dance from spec §1.2, then falls back after 30 ms to Alt-down / SetForegroundWindow / VK 0xE8 / Alt-up (the mask key stops a menu bar from opening). It verifies within 300 ms and returns immediately if the window is already foreground.
  - set_rect/dock: `rect` is the **visible frame**. The invisible borders (GetWindowRect minus DWMWA_EXTENDED_FRAME_BOUNDS) are added around it, so the visible edge lands flush. Maximized or minimized windows go straight to the target with one `SetWindowPlacement` (restored border = maximized overhang − 1 px), and a verifying `SetWindowPos(ASYNCWINDOWPOS)` pass corrects the rest. Hung windows are refused (`IsHungAppWindow`).
  - show: uses `ShowWindowAsync` and waits for the state change. close posts `WM_CLOSE` and reports whether the window is gone after 500 ms.
- **shell::powershell**: runs pwsh (found on the merged PATH) or else powershell 5.1, with `-NoProfile -NonInteractive -NoLogo`, `CREATE_NO_WINDOW|CREATE_NEW_PROCESS_GROUP` and the registry-merged env (spec §1.4: PYTHONHOME removed, PATH merged and de-duplicated, PATHEXT, identity vars, NO_COLOR=1).
  - Warm standby pool (default 2, env `WINMCP_PS_STANDBY` 1..4). Each standby has booted and warmed the cmdlets, Out-Default and the AMSI path, and blocks reading its whole script from stdin as UTF-8, so every call still gets a fresh process. The pool is refilled after each call.
  - A per-process nonce sentinel on stdout and stderr carries the exit status (pwsh `-Command` semantics: 0 or 1, and `exit N` wins). The call returns without waiting for .NET shutdown.
  - Timeout uses `TerminateJobObject`, which kills the whole tree. KILL_ON_JOB_CLOSE is deliberately not set: GUI apps the script starts (Start-Process notepad) must survive a normal finish.
- **terminal**: each session is one hidden PowerShell host process with one long-lived runspace. Commands are dot-sourced at global scope, so cwd, variables, functions and modules persist. Output is `*>&1 | Out-String -Stream`, so all streams are merged in order and streamed line by line. A unique `\x01WMCPEND` sentinel carries the status.
  - Exit code: `$LASTEXITCODE` if non-zero, else 1 if the command added errors, else 0. It is 130 when interrupted, and -1 while still running.
  - On timeout the command keeps running; `read` returns new output plus `[still running]` or `[finished, exit code N]`.
  - **interrupt** = `PowerShell.Stop()` on the running pipeline (sent as `STOP` on stdin). Native child processes started by *this* command are killed first, matched by parent pid and creation time. If the pipeline does not stop within 2 s, the session's process tree is killed and the session is reset. `GenerateConsoleCtrlEvent` is not used: it would mean attaching the server to the session's console.
- **fs**: exact spec §1.5 wording. Paths resolve from FOLDERID_Desktop. Glob covers fnmatch (case-insensitive) plus `**`. Writes use text-mode CRLF, but an existing `\r\n` is not doubled. Reads use universal newlines and strip a BOM. Deleting a drive root is refused.
- **process**: one `NtQuerySystemInformation(SystemProcessInformation)` call per snapshot. CPU% is Task-Manager style (whole machine), computed against a cached sample that is 200 ms to 5 s old. A background sampler runs every 500 ms for 30 s after the last call, so only the first call pays a 100 ms double sample. Output follows the tabulate "simple" format. kill uses `TerminateProcess` and refuses to kill the server's own pid.
- **registry**: native Reg* APIs. Accepted path forms: `HKCU:`/`HKLM:`/`HKCR:`/`HKU:`/`HKCC:`, `Registry::HKEY_*`, `Microsoft.PowerShell.Core\Registry::`, and `HKEY_*\` with or without a colon.
  - Values are shown PowerShell-style: DWORD and QWORD as signed numbers, REG_EXPAND_SZ expanded, Binary and Multi one per line for get, and `{a, b, c, d...}` for Format-List.
  - Value parsing: decimal or 0x hex; Binary as "1,2,0xFF"; MultiString split on `\n`.
  - Deleting a hive or a top-level key (e.g. `HKCU:\Software`) is refused.

## Measured (release build, this desktop, warm medians; `cargo run -p wm-sys --release --example bench`)
| Operation | Time |
|---|---|
| app index cold / cached | 0.8–1.25 s (293 apps) / 0.03–0.07 ms |
| launch Notepad (to window detected) | 0.69–1.05 s (Notepad startup; our part is a few ms of COM + 10 ms poll granularity) |
| switch_to already-foreground / from minimized | 0.02 ms / 290–490 ms (system restore animation) |
| set_rect (normal window) | 26 ms, up to 150 ms right after a restore while Notepad is busy (app's own message processing) |
| dock from normal / from maximized | 1.5 ms / 108 ms (one SetWindowPlacement; the un-maximize animation inside it is the cost) |
| maximize / restore / close | 1.5 ms / 45–66 ms / 154–173 ms |
| PowerShell `Get-Date -Format o` warm round trip | **26–35 ms** (median 27). Cold spawn is ~1000 ms here; the old server needed 400–1500 ms |
| PowerShell back-to-back (2nd standby) | 32–45 ms |
| PowerShell timeout 0.5 s → tree killed | 521 ms |
| terminal run `'hi'` | 6.2 ms (command itself ~1 ms) |
| terminal interrupt of `ping -n 30` | 310 ms total (incl. the 300 ms run timeout) |
| process list first / later | 110 ms / 4.4–7.4 ms |
| registry set+get / list key / list HKLM CurrentVersion | 0.05 ms / 0.15 ms / 1.1–5.4 ms |
| fs write+read / list 20 files / search 507 `*.sys` | 1.2 ms / 1 ms / 1.7 ms |

About the PowerShell overhead: in a warm pwsh here, every new script text costs ~14 ms to compile and run (measured: 12–15 ms per unique `[scriptblock]::Create` + invoke), which is consistent with the AMSI/Defender scan of new script blocks. That scan is a security control we leave alone, so "command + ≤ 20 ms" is not reachable on this machine; we land at command + ~25–30 ms. The `WINMCP_PS_DEBUG` env var prints the per-call breakdown.

## Verified live (`examples/bench.rs`, ALL PASS)
- Index: 293 apps, `notepad` → `记事本`.
- Launched our own Notepad and checked that the window is new and the process is notepad; window tests are skipped otherwise. Then: minimize → switch_to (restored and foreground) → set_rect (frame exactly 200,150 900×600) → maximize → dock right 768 (visible frame (1152,0)-(1920,1020) = work area right edge; PNG `target-wm-sys/sys-dock-right.png` checked visually) → dock left → maximize/restore → close (window gone). Notepad restores its previous session tabs into the new window; WM_CLOSE keeps that session.
- PowerShell: UTF-8 round trip (`héllo 世界`), stderr kept, `exit 3`, `cmd /c exit 7` → 1, cwd, timeout kill.
- Terminal: cd and variable persistence, merged ordered streams + exit 7, error → 1, timeout then `read` until `[finished, exit code 0]`, interrupt kills the native ping while session state survives, list, close.
- Process kill of our own `ping` child; registry and fs unit tests (live under `HKCU\Software\winmcp-test`, removed afterwards; temp dirs removed).
- No leftover processes: standbys exit on stdin EOF when the owner dies.

## Limitations
- PowerShell overhead is bounded by AMSI (see above). Each standby pwsh holds ~70 MB.
- Terminal sessions have no console host: `Read-Host` and other interactive prompts fail. Output is formatted at width 250.
- If a timed-out terminal command finishes and `run` is called before `read`, its remaining output is discarded.
- `launch` with `cwd` is ignored for packaged (AUMID) apps.
- Restore/un-maximize animations (≈100–250 ms) are system-side; window ops on apps that are busy wait for the app (ASYNCWINDOWPOS, capped at 300 ms).
- The Alt-trick foreground fallback injects Alt + VK 0xE8 when plain SetForegroundWindow is refused.
