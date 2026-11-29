# wm-capture: notes

## Implemented

| Module | What it does |
|---|---|
| `dda.rs` | Persistent DXGI Desktop Duplication. It enumerates adapters with `EnumAdapters1` and keeps only outputs that are `AttachedToDesktop`, with one D3D11 device (BGRA support) per adapter that owns such an output. It tries `IDXGIOutput5::DuplicateOutput1(B8G8R8A8)` first and falls back to `DuplicateOutput`. After (re)creating a duplication it waits up to 100 ms for the first frame. Each new frame takes one GPU copy into a full-size staging texture, which is also the cache: on `WAIT_TIMEOUT` the last frame is reused, and the requested sub-rect is cropped while mapping. `ACCESS_LOST`/`INVALID_CALL` recreate the duplication. A failed reopen means 750 ms of GDI backoff. Outputs are re-enumerated when the monitor layout fingerprint changes. Rotated outputs are remapped. An output that never yields a frame marks DDA degraded for the whole process (#371). `primary_adapter()` picks the GPU for WGC so its textures stay on the same adapter. |
| `gdi.rs` | BitBlt fallback from the screen DC into a 32 bpp DIB, without CAPTUREBLT. Also `PrintWindow(PW_RENDERFULLCONTENT)`. |
| `wgc.rs` | Windows.Graphics.Capture per window: `CreateForWindow`, a `CreateFreeThreaded` pool, no cursor, `IsBorderRequired(false)`, and a borderless access request once. Sessions are cached per HWND for 30 s (at most 12). The FrameArrived handler keeps only the newest frame, so a warm grab is one GPU sub-rect copy plus a map. A session whose border cannot be turned off is closed straight after its grab. |
| `compose.rs` | Window stack (z-order) and the hide plan. The repaint area is the **exact region** of each hidden window: frame ∪ window rect plus the DWM shadow margin, minus the opaque kept windows above it, clipped to the monitors. It is not a union box. Rounded corners of kept windows above stay in the region, so those windows get repainted with alpha. Each kept window that shows through the region is painted bottom-to-top, and fully covered ones are skipped. Our own PID, cloaked and minimized windows, and click-through overlays (`LAYERED`+`TRANSPARENT`) are ignored. Also has the occlusion test for `capture_window`. |
| `wallpaper.rs` | Fallback background from `IDesktopWallpaper`: path and position per monitor, background colour, fill/fit/stretch/center/span/tile. The image is decoded once with WIC and the rendered result is cached per monitor. It is re-checked at most every 2 s and invalidated when the path or the file's mtime changes. |
| `image.rs`, `draw.rs` | `fit`: fast_image_resize with CatmullRom (SIMD), or no copy when no scaling is needed. `encode`: PNG via `png` 0.18 with `Compression::Fast` (fdeflate), RGB8 and the adaptive filter; JPEG via jpeg-encoder with AVX2 and 4:2:0. `annotate`: 2 px boxes in deterministic golden-angle colours, labels in an embedded 5×7 digit font (2× scale on images ≥ 600 px tall), an anti-aliased cursor ring with a crosshair, and a grid. |

`Capturer` holds a single `parking_lot::Mutex<Inner>`. COM is set up as MTA once per thread.

- **`capture(rect, hide)`** grabs the screen through DDA (GDI as fallback). If `hide` matches any windows, it repaints the plan region with this background chain: a WGC capture of the **Progman desktop window** (wallpaper *and* icons), then IDesktopWallpaper, then black. Kept windows come from WGC, with PrintWindow as fallback. `CaptureInfo.hidden` gets the repainted rects. Backend strings look like `dxgi`, `gdi`, `dxgi+compose (desktop wgc×1)` or `dxgi+compose (wallpaper printwindow×1)`.
- **`capture_window(h)`** returns "window not found" or "window is minimized" as errors. The frame is `DWMWA_EXTENDED_FRAME_BOUNDS`. A window that is unoccluded, uncloaked and fully on a monitor gets a DDA crop (backend `dxgi`). Otherwise it uses WGC (`wgc`), then PrintWindow (`printwindow`). Premultiplied pixels are flattened onto black.

**Public items added to the contract:** `Capturer::wgc_status() -> String` (diagnostics), `Capturer::reset()` (call after WM_DISPLAYCHANGE), and `pub use draw::id_color` (`fn(u32) -> [u8; 3]`, the annotation colour for an id). `backend_name()` returns `"dxgi"`/`"gdi"` (the last screen backend used), or `"gdi (dxgi degraded: …)"`.

**Environment switches (diagnostics):**
- `WINMCP_CAPTURE_NO_WGC=1` forces the PrintWindow paths.
- `WINMCP_CAPTURE_WALLPAPER_ONLY=1` skips the Progman WGC background.

## Measured (examples/bench.rs, release, this desktop: 1920×1080 @ 120 dpi, Intel UHD 630; medians)

Another agent was compiling in parallel, so the numbers vary by about ±30 % between runs.

| Operation | Result | Target |
|---|---|---|
| Full-screen capture, cold (DXGI factory, device and duplication) | 770–960 ms, once. Use `warm_up()` in the background | — |
| Full-screen capture, warm, new desktop frame | **5.5 ms** (7.0 ms before the single-copy staging change) | ≤ 8 |
| Full-screen capture, warm, cached frame (WAIT_TIMEOUT) | 3.7–4.4 ms | |
| 800×600 sub-rect capture | 0.7–1.1 ms | |
| PNG encode 1920×1080 (real screen, 390–460 KB) | **8.9–10.3 ms** | ≤ 15 |
| JPEG q80 encode 1920×1080 (190–240 KB) | 17.5–20 ms | (opt-in) |
| fit 4K→1080p (synthetic) | 10.6–15.6 ms | |
| annotate (60 boxes + cursor + grid) | 2.4–3.5 ms | |
| hide-claude, cold (Progman WGC session start) | 280–300 ms, once | |
| hide-claude, warm (Claude maximized; desktop behind it) | **11–20 ms** (capture 3–7 + compose 8–10) | ≤ 40 |
| hide notepad over Claude, warm (desktop + Claude via WGC) | **20–24 ms** | ≤ 40 |
| hide, PrintWindow fallback forced | 50 ms | |
| `capture_window`, unoccluded (Claude 1920×1020, taskbar), DDA | 3.2–4.3 ms / 0.4–0.6 ms | ≤ 30 |
| `capture_window`, Claude occluded by notepad, WGC | cold 5.7–8.8 ms, warm **7.8–8.8 ms** | ≤ 30 |
| `capture_window`, occluded, PrintWindow forced | 38–50 ms | |

## Verified live (PNG files in `target-wm-capture/shots`, inspected)

- `hide_claude.png` vs `plain.png`: the maximized Claude window is gone. What shows is the real desktop with all its icons and the correct wallpaper framing, the taskbar is intact, and nothing changed on screen. The wallpaper-only fallback renders the same framing, without icons.
- `notepad` mode: the bench opens its own notepad over Claude, hides it by HWND and compares the result with a capture taken before notepad opened. Inside the notepad frame, 97.5 % of pixels differ while it is shown and **0.13 %** (mean abs diff 0.15) once hidden. That residue is the live Claude UI updating. In a 60 px band around the frame (the shadow), the mean diff goes from 5.3 shown to **0.00** hidden. With PrintWindow forced the diff is 0.01 %. Notepad was closed by its HWND each time, and tasklist confirms none is left.
- `claude_occluded.png`: the Claude window captured through WGC while notepad covered it shows full content and no notepad. The PrintWindow output is pixel-identical (mean diff 0.0).
- Partly off-screen rects come back opaque black outside the monitors. Minimized windows return "window is minimized".
- 11 unit tests cover region maths, the hide plan (exact region, skipping covered windows, corners, off-monitor clipping), occlusion, rotation mapping, blending and rounded corners, the fit rule and encoders, annotation pixels and wallpaper placement.

## Known limitations

- Not testable here: multi-monitor, rotated outputs and the GDI-only (VM/RDP) path. They are implemented and covered by unit tests only, since this machine has one attached 1080p output.
- Kept windows that use a DWM backdrop (Mica/Acrylic) are composited from WGC alpha over the repainted background. Translucent pixels can differ slightly from DWM's blurred backdrop.
- DWM shadows of *kept* windows that fall inside the region are not reproduced (WGC frames contain no shadow). The hidden window's own shadow is removed (margins measured at 28/20/28/44 px at 96 dpi, scaled by DPI).
- Click-through overlays from other apps are left out of the repaint, so they vanish inside the hidden region.
- The first WGC session per window costs about 5–30 ms, and about 300 ms for the very first session in a process. Up to 12 sessions stay warm for 30 s, holding GPU frames of about 8–16 MB each.
- fit is single-threaded (10–15 ms at 4K). JPEG at 1080p takes about 18 ms, the speed of jpeg-encoder's AVX2 path. PNG stays the fast default.
- Cold DDA init is about 0.8–0.9 s (D3D device and driver load). The server should call `warm_up()` on a background thread at startup.
