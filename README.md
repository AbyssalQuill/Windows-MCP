# Windows MCP

`winmcp` is a native Windows desktop-control MCP server. It captures the desktop, reads accessibility trees, and operates applications through a local [stdio connection](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports#stdio).

- **See the desktop:** Get PNG or JPEG screenshots of a monitor, region, or window. Claude windows are hidden by default; pass `hide: []` to include them.
- **Work with accessible controls:** `Snapshot` returns a Windows UI Automation tree with element IDs. Use an ID from the latest snapshot or pass physical screen coordinates to pointer tools. `Actions` batches steps into one call.
- **Share control:** An orange border marks the active lease, the AI pointer shows where actions land, and captures briefly brighten the border. Press **Esc** to force-stop the AI at once (the chord Ctrl+Alt+Shift+Backspace does the same), or move the mouse deliberately to take over. Use `Control` with `action: "release"` to end a lease from the client.
- **One pointer on screen:** While the AI works, the system pointer is hidden and a rounded white-gold arrowhead stands in for it. The arrow glides along a gentle arc, leans into its motion by up to about 52 degrees, and nods now and then while it waits. Your pointer returns the moment you take over or the lease ends, and a small guard process brings it back even if the server is killed (`WINMCP_HIDE_CURSOR=0` keeps the system pointer visible).
- **Pick the pointer speed:** The AI pointer has two speeds. `normal` (the default) glides with an ease-in-out curve in 260 to 520 ms, depending on the distance, so the eye can follow it; a run of queued clicks speeds it up so it never trails far behind. `instant` jumps straight to each point. Switch at any time with `Control` `{"action": "cursor_speed", "speed": "instant"}`, or set the default with `WINMCP_CURSOR_SPEED`. The pointer is only drawn on top of the screen: real input never waits for it in either mode.
- **Use local tools:** `App`, `Browser`, and `Terminal` operate windows, browsers, and shells. PowerShell, file, process, clipboard, and registry tools are also available.

## Build and connect

Build on Windows with Rust's MSVC toolchain and the Visual C++ Build Tools:

```powershell
cargo build --release --locked
```

Add the executable to the host's MCP configuration, using its absolute path:

```json
{
  "mcpServers": {
    "windows": {
      "command": "C:/path/to/target/release/winmcp.exe",
      "args": []
    }
  }
}
```

Start a fresh MCP session after changing the configuration. Try `Control` with `action: "status"`, then `Snapshot`. The server runs in the signed-in Windows desktop session and uses the permissions of the account that launched it.

| Environment variable | Default | Effect |
| --- | --- | --- |
| `WINMCP_HIDE` | `claude` | Comma-separated process names to hide in captures. |
| `WINMCP_MAX_IMAGE` | `1920x1080` | Maximum screenshot dimensions. |
| `WINMCP_MAX_ELEMENTS` | `500` | Maximum number of UI Automation elements per snapshot. |
| `WINMCP_LEASE_SECS` | `15` | How long the lease stays active after the last desktop call. |
| `WINMCP_BLOCK_INPUT` | `true` | Pause physical input during an active lease. |
| `WINMCP_CURSOR_SPEED` | `normal` | AI pointer speed: `normal` (smooth glide) or `instant` (jumps). |
| `WINMCP_HIDE_CURSOR` | `true` | Hide the system pointer while the AI arrow is shown. |

## Verify locally

```powershell
cargo test --workspace --locked
cargo run --release -p wm-control --example render_preview
python bench/bench.py new
```

Run the benchmark in an interactive desktop session. It reports the first result and the median of four warm requests per tool. For comparison with a Python installation, use `python bench/bench.py old --old-exe <path> --old-pythonpath <path>`. Omit `--save` to keep screenshots and accessibility trees off disk.

One local run against the patched Python server produced these round-trip times. Both servers ran directly over stdio; the snapshot used each server's default element selection. Results vary with the active desktop.

| Operation | Patched Python | Rust |
| --- | ---: | ---: |
| Process start through initialize reply | 6,959 ms | 335 ms |
| Full desktop screenshot, PNG, no window hiding | 128 ms | 84 ms |
| UI Automation snapshot | 28,071 ms | 168 ms |
| PowerShell `Get-Date` | 805 ms | 31 ms |

See the [workspace design](docs/DESIGN.md) for component details, and the [tool definitions](crates/server/src/tools.rs) for request schemas.
