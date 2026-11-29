//! Clipboard text get/set with OpenClipboard retry (10 x 5 ms).

use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::core::w;

struct Open;

impl Open {
    fn new() -> anyhow::Result<Self> {
        let mut last = None;
        for i in 0..10 {
            match unsafe { OpenClipboard(None) } {
                Ok(()) => return Ok(Open),
                Err(e) => last = Some(e),
            }
            if i < 9 {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        anyhow::bail!("Clipboard is locked by another application ({})", last.map(|e| e.message()).unwrap_or_default())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn read_unicode() -> Option<String> {
    unsafe {
        IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).ok()?;
        let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
        let g = HGLOBAL(h.0);
        let p = GlobalLock(g) as *const u16;
        if p.is_null() {
            return None;
        }
        let max = GlobalSize(g) / 2;
        let s = std::slice::from_raw_parts(p, max);
        let n = s.iter().position(|&c| c == 0).unwrap_or(max);
        let out = String::from_utf16_lossy(&s[..n]);
        let _ = GlobalUnlock(g);
        Some(out)
    }
}

pub fn get_text() -> anyhow::Result<Option<String>> {
    let _o = Open::new()?;
    Ok(read_unicode())
}

pub fn set_text(text: &str) -> anyhow::Result<()> {
    set_text_ex(text, false)
}

fn alloc_global(bytes: &[u8]) -> anyhow::Result<HGLOBAL> {
    unsafe {
        let g = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let p = GlobalLock(g) as *mut u8;
        if p.is_null() {
            let _ = GlobalFree(Some(g));
            anyhow::bail!("GlobalLock failed");
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(g);
        Ok(g)
    }
}

/// Set CF_UNICODETEXT. `transient` marks the data with
/// ExcludeClipboardContentFromMonitorProcessing / CanIncludeInClipboardHistory=0
/// so Win+V history and cloud clipboard ignore it (used for paste_text).
pub(crate) fn set_text_ex(text: &str, transient: bool) -> anyhow::Result<()> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0); // size in UTF-16 units + NUL (astral-safe)
    let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let _o = Open::new()?;
    unsafe {
        EmptyClipboard()?;
        let g = alloc_global(&bytes)?;
        if let Err(e) = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(g.0))) {
            let _ = GlobalFree(Some(g));
            return Err(e.into());
        }
        if transient {
            let ex = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
            if ex != 0 {
                if let Ok(g) = alloc_global(&[0, 0, 0, 0]) {
                    if SetClipboardData(ex, Some(HANDLE(g.0))).is_err() {
                        let _ = GlobalFree(Some(g));
                    }
                }
            }
            let hist = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
            if hist != 0 {
                if let Ok(g) = alloc_global(&0u32.to_le_bytes()) {
                    if SetClipboardData(hist, Some(HANDLE(g.0))).is_err() {
                        let _ = GlobalFree(Some(g));
                    }
                }
            }
        }
    }
    Ok(())
}

// ------------------------------------------------------------ paste restore

use parking_lot::Mutex;
use windows::Win32::System::DataExchange::{CountClipboardFormats, EnumClipboardFormats};

/// Every HGLOBAL-backed clipboard format (text, DIB images, HTML, file lists,
/// app formats). GDI-handle formats are skipped; the system re-synthesises
/// CF_BITMAP etc. from CF_DIB.
#[derive(Clone, Default)]
struct Snapshot {
    formats: Vec<(u32, Vec<u8>)>,
    text: Option<String>,
}

const MAX_SNAPSHOT: usize = 64 << 20;

fn snapshot() -> anyhow::Result<Snapshot> {
    let _o = Open::new()?;
    let mut s = Snapshot { text: read_unicode(), ..Default::default() };
    let mut total = 0usize;
    unsafe {
        if CountClipboardFormats() == 0 {
            return Ok(s);
        }
        let mut f = 0u32;
        loop {
            f = EnumClipboardFormats(f);
            if f == 0 {
                break;
            }
            // CF_BITMAP, METAFILEPICT, PALETTE, ENHMETAFILE, OWNERDISPLAY, DSP* are GDI handles.
            if matches!(f, 2 | 3 | 9 | 14 | 0x80 | 0x82 | 0x83 | 0x8E) {
                continue;
            }
            let Ok(h) = GetClipboardData(f) else { continue };
            let g = HGLOBAL(h.0);
            let n = GlobalSize(g);
            if n == 0 || total + n > MAX_SNAPSHOT {
                continue;
            }
            let p = GlobalLock(g) as *const u8;
            if p.is_null() {
                continue;
            }
            s.formats.push((f, std::slice::from_raw_parts(p, n).to_vec()));
            let _ = GlobalUnlock(g);
            total += n;
        }
    }
    Ok(s)
}

fn restore_snapshot(s: &Snapshot) -> anyhow::Result<()> {
    let _o = Open::new()?;
    unsafe {
        EmptyClipboard()?;
        for (f, bytes) in &s.formats {
            if let Ok(g) = alloc_global(bytes) {
                if SetClipboardData(*f, Some(HANDLE(g.0))).is_err() {
                    let _ = GlobalFree(Some(g));
                }
            }
        }
    }
    Ok(())
}

struct Pending {
    generation: u64,
    /// What we put on the clipboard for the paste.
    pasted: String,
    /// The user's clipboard before the first of a run of pastes.
    original: Snapshot,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
static GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Restore delay after Ctrl+V (env WINMCP_PASTE_RESTORE_MS, default 400): the
/// target app reads the clipboard when it processes the keystroke, which we
/// cannot observe, so the restore runs on a background thread.
fn restore_delay() -> u64 {
    wm_core::util::env_u64("WINMCP_PASTE_RESTORE_MS", 400)
}

/// Put `text` on the clipboard for a paste; returns the generation to pass
/// to `schedule_restore`.
pub(crate) fn begin_paste(text: &str) -> anyhow::Result<u64> {
    let mut p = PENDING.lock();
    // Back-to-back pastes: keep the user's original, not our own paste.
    let original = match p.take() {
        Some(prev) if get_text().ok().flatten().as_deref() == Some(prev.pasted.as_str()) => prev.original,
        _ => snapshot()?,
    };
    let generation = GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    *p = Some(Pending { generation, pasted: text.to_string(), original });
    drop(p);
    set_text_ex(text, true)?;
    Ok(generation)
}

pub(crate) fn schedule_restore(generation: u64) {
    let delay = restore_delay();
    std::thread::Builder::new()
        .name("winmcp-clip-restore".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(delay));
            restore_if(generation);
        })
        .ok();
}

fn restore_if(generation: u64) {
    let mut p = PENDING.lock();
    if p.as_ref().map(|c| c.generation) != Some(generation) {
        return;
    }
    let cur = p.take().unwrap();
    // Guard: only restore if nobody replaced the clipboard meanwhile.
    if get_text().ok().flatten().as_deref() == Some(cur.pasted.as_str()) {
        let _ = restore_snapshot(&cur.original);
    }
}

/// Run a pending paste restore now (call before exit, or in tests).
pub fn flush_pending_restore() {
    let generation = PENDING.lock().as_ref().map(|p| p.generation);
    if let Some(g) = generation {
        restore_if(g);
    }
}

/// Clipboard text and the number of formats on it (for diagnostics).
pub fn describe() -> anyhow::Result<(Option<String>, usize)> {
    let s = snapshot()?;
    Ok((s.text, s.formats.len()))
}
