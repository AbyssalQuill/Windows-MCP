//! Job objects: tree-kill for timed-out commands. We deliberately do NOT set
//! KILL_ON_JOB_CLOSE: a script that starts a GUI app (Start-Process notepad)
//! must not lose it when the command finishes; only timeouts/interrupts kill
//! the tree, via `terminate()`.

use std::os::windows::io::AsRawHandle;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject};

pub(crate) struct Job(HANDLE);

unsafe impl Send for Job {}
unsafe impl Sync for Job {}

impl Job {
    pub fn for_child(child: &std::process::Child) -> Option<Job> {
        unsafe {
            let h = CreateJobObjectW(None, None).ok()?;
            let ph = HANDLE(child.as_raw_handle());
            if AssignProcessToJobObject(h, ph).is_err() {
                let _ = CloseHandle(h);
                return None;
            }
            Some(Job(h))
        }
    }
    pub fn terminate(&self) {
        unsafe {
            let _ = TerminateJobObject(self.0, 1);
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Wait for a child with a timeout (no polling). true = exited.
pub(crate) fn wait_child(child: &std::process::Child, timeout_ms: u64) -> bool {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::WaitForSingleObject;
    let ms = timeout_ms.min(u32::MAX as u64 - 1) as u32;
    unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), ms) == WAIT_OBJECT_0 }
}
