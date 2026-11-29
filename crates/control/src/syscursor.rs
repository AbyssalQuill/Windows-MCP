//! Hide the system pointer while the AI arrow is on screen, so the user sees one pointer.
//!
//! Real input moves the system pointer to each target at once, while the AI arrow glides there;
//! with both visible the user would see two pointers. `hide` swaps every standard system
//! cursor for a fully transparent one (SetSystemCursor) and `restore` reloads the user's cursor
//! scheme (SPI_SETCURSORS), which is the documented way to undo SetSystemCursor.
//!
//! The swap is system wide and survives this process, so every exit path restores it: lease
//! end, takeover, overlay shutdown, and `guard`, a tiny helper process that waits for the server
//! to exit (even when it is killed) and then reloads the scheme.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::*};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenEventW, OpenProcess, PROCESS_SYNCHRONIZE, ResetEvent, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateCursor, OCR_APPSTARTING, OCR_CROSS, OCR_HAND, OCR_HELP, OCR_IBEAM, OCR_NO, OCR_NORMAL, OCR_SIZEALL,
    OCR_SIZENESW, OCR_SIZENS, OCR_SIZENWSE, OCR_SIZEWE, OCR_UP, OCR_WAIT, SPI_SETCURSORS, SYSTEM_CURSOR_ID,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetSystemCursor, SystemParametersInfoW,
};
use windows::core::PCWSTR;

static ENABLED: AtomicBool = AtomicBool::new(false);
static HIDDEN: AtomicBool = AtomicBool::new(false);
/// Manual-reset event named after this process, signalled while it has the pointer hidden. The
/// guard reads it after this process dies: several servers (Claude's and Codex's, say) can run
/// at once, and a guard must not undo another server's hiding when its own server exits idle.
static MARKER: AtomicIsize = AtomicIsize::new(0);

fn marker_name(pid: u32) -> Vec<u16> {
    format!("Local\\winmcp-cursor-hidden-{pid}\0").encode_utf16().collect()
}

/// Create this process's marker event; call before starting the guard so it can open it.
pub fn init_marker() {
    if MARKER.load(Acquire) != 0 {
        return;
    }
    let name = marker_name(std::process::id());
    if let Ok(h) = unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr())) } {
        if MARKER.compare_exchange(0, h.0 as isize, AcqRel, Acquire).is_err() {
            let _ = unsafe { CloseHandle(h) };
        }
    }
}

fn marker() -> Option<HANDLE> {
    match MARKER.load(Acquire) {
        0 => None,
        h => Some(HANDLE(h as *mut core::ffi::c_void)),
    }
}

// OCR_PIN and OCR_PERSON (32671, 32672) are not in every SDK; they are set by number.
const IDS: [SYSTEM_CURSOR_ID; 16] = [
    OCR_NORMAL,
    OCR_IBEAM,
    OCR_WAIT,
    OCR_CROSS,
    OCR_UP,
    OCR_SIZENWSE,
    OCR_SIZENESW,
    OCR_SIZEWE,
    OCR_SIZENS,
    OCR_SIZEALL,
    OCR_NO,
    OCR_HAND,
    OCR_APPSTARTING,
    OCR_HELP,
    SYSTEM_CURSOR_ID(32671),
    SYSTEM_CURSOR_ID(32672),
];

/// Turn hiding on or off (env WINMCP_HIDE_CURSOR, default on). Off also restores at once.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Relaxed);
    if !on {
        restore();
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Relaxed)
}

pub fn hidden() -> bool {
    HIDDEN.load(Relaxed)
}

/// Replace every standard cursor with a transparent one. No-op when disabled or already hidden.
pub fn hide() {
    if !enabled() || HIDDEN.swap(true, AcqRel) {
        return;
    }
    // A 32x32 monochrome cursor: AND mask all ones keeps the screen, XOR all zeros adds nothing.
    let and = [0xFFu8; 128];
    let xor = [0u8; 128];
    if let Some(m) = marker() {
        let _ = unsafe { SetEvent(m) };
    }
    let hinst = unsafe { GetModuleHandleW(PCWSTR::null()) }.ok().map(|m| m.into());
    for id in IDS {
        // SetSystemCursor takes ownership of (and destroys) the handle, so each id needs its own.
        if let Ok(c) = unsafe { CreateCursor(hinst, 0, 0, 32, 32, and.as_ptr().cast(), xor.as_ptr().cast()) } {
            let _ = unsafe { SetSystemCursor(c, id) };
        }
    }
}

/// Reload the user's cursor scheme if this process hid it.
pub fn restore() {
    if HIDDEN.swap(false, AcqRel) {
        reload();
        if let Some(m) = marker() {
            let _ = unsafe { ResetEvent(m) };
        }
    }
}

fn reload() {
    let _ = unsafe { SystemParametersInfoW(SPI_SETCURSORS, 0, None, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) };
}

/// Body of the guard process: wait until process `pid` exits, then reload the cursor scheme if
/// that process still had the pointer hidden. Holding the marker's handle keeps the event alive
/// after its owner dies. Without a marker (an older server) it reloads anyway, which only costs
/// a needless reload.
pub fn guard(pid: u32) {
    let name = marker_name(pid);
    let marker = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) }.ok();
    if let Ok(h) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        unsafe { WaitForSingleObject(h, INFINITE) };
        let _ = unsafe { CloseHandle(h) };
    }
    let hidden = marker.is_none_or(|m| unsafe { WaitForSingleObject(m, 0) } == WAIT_OBJECT_0);
    if hidden {
        reload();
    }
}
