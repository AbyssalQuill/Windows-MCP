//! COM plumbing: a small pool of persistent MTA threads, a Send wrapper for
//! UIA pointers, VARIANT / SAFEARRAY helpers and the shared UIA client.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, SAFEARRAY,
};
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayDestroy};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VT_ARRAY, VT_BOOL, VT_BSTR, VT_I2, VT_I4, VT_INT, VT_R4, VT_R8, VT_UI4, VariantClear,
};
use windows::Win32::UI::Accessibility::*;
use windows::core::{BSTR, Interface};

/// Wrapper that lets a COM pointer cross threads. Sound here because every
/// UIA object we hold was created on, and is only used from, MTA threads of
/// this process (UIA client objects are free-threaded inside the MTA).
pub struct Mta<T>(pub T);
unsafe impl<T> Send for Mta<T> {}
unsafe impl<T> Sync for Mta<T> {}
impl<T: Clone> Clone for Mta<T> {
    fn clone(&self) -> Self {
        Mta(self.0.clone())
    }
}

// ---------------------------------------------------------------- pool

type Job = Box<dyn FnOnce() + Send + 'static>;

/// Elastic pool of persistent MTA threads: starts with `POOL_MIN` and grows
/// (up to `POOL_MAX`) whenever a job arrives while no worker is idle, so a
/// provider stuck past its timeout can never starve or deadlock other calls.
pub struct Pool {
    tx: Sender<Job>,
    rx: Receiver<Job>,
    idle: Arc<AtomicUsize>,
    total: AtomicUsize,
}

pub const POOL_MIN: usize = 6;
pub const POOL_MAX: usize = 48;

impl Pool {
    fn start() -> Pool {
        let (tx, rx): (Sender<Job>, Receiver<Job>) = unbounded();
        let p = Pool { tx, rx, idle: Arc::new(AtomicUsize::new(0)), total: AtomicUsize::new(0) };
        for _ in 0..POOL_MIN {
            p.grow();
        }
        p
    }

    fn grow(&self) {
        let i = self.total.fetch_add(1, Ordering::SeqCst);
        let rx = self.rx.clone();
        let idle = self.idle.clone();
        idle.fetch_add(1, Ordering::SeqCst);
        let r = std::thread::Builder::new().name(format!("wm-uia-{i}")).stack_size(8 << 20).spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            while let Ok(job) = rx.recv() {
                idle.fetch_sub(1, Ordering::SeqCst);
                // A panicking job must not kill the worker.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                idle.fetch_add(1, Ordering::SeqCst);
            }
        });
        if r.is_err() {
            self.idle.fetch_sub(1, Ordering::SeqCst);
            self.total.fetch_sub(1, Ordering::SeqCst);
        }
    }

    pub fn spawn(&self, f: impl FnOnce() + Send + 'static) {
        if self.idle.load(Ordering::SeqCst) <= self.rx.len() && self.total.load(Ordering::SeqCst) < POOL_MAX {
            self.grow();
        }
        let _ = self.tx.send(Box::new(f));
    }

    /// Run `f` on an MTA worker and wait for the result (bounded by `timeout`).
    pub fn run<R: Send + 'static>(&self, timeout: Duration, f: impl FnOnce() -> R + Send + 'static) -> Result<R> {
        let (rtx, rrx) = bounded(1);
        self.spawn(move || {
            let _ = rtx.send(f());
        });
        rrx.recv_timeout(timeout).map_err(|_| anyhow!("UI Automation call timed out after {} ms", timeout.as_millis()))
    }
}

pub fn pool() -> &'static Pool {
    static P: OnceLock<Pool> = OnceLock::new();
    P.get_or_init(Pool::start)
}

// ---------------------------------------------------------------- client

pub struct Client {
    pub uia: IUIAutomation,
    /// ControlView condition (the default tree filter).
    pub control_view: IUIAutomationCondition,
}

pub const TIMEOUT_MS: u32 = 1500;

/// The process-wide UIA client, created on an MTA worker the first time.
/// Must only be dereferenced on pool threads.
pub fn client() -> Result<&'static Mta<Client>> {
    static C: OnceLock<std::result::Result<Mta<Client>, String>> = OnceLock::new();
    let r = C.get_or_init(|| {
        pool()
            .run(Duration::from_secs(5), || unsafe {
                let uia: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
                    .map_err(|e| format!("CoCreateInstance(CUIAutomation8): {e}"))?;
                if let Ok(u2) = uia.cast::<IUIAutomation2>() {
                    let _ = u2.SetConnectionTimeout(TIMEOUT_MS);
                    let _ = u2.SetTransactionTimeout(TIMEOUT_MS);
                }
                let control_view = uia.ControlViewCondition().map_err(|e| e.to_string())?;
                Ok(Mta(Client { uia, control_view }))
            })
            .map_err(|e| e.to_string())
            .and_then(|r| r)
    });
    r.as_ref().map_err(|e| anyhow!("{e}"))
}

// ---------------------------------------------------------------- VARIANT

pub struct Var(pub VARIANT);

impl Drop for Var {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

impl Var {
    pub fn vt(&self) -> u16 {
        unsafe { self.0.Anonymous.Anonymous.vt.0 }
    }
    fn set(vt: VARENUM, f: impl FnOnce(&mut VARIANT)) -> Var {
        let mut v = VARIANT::default();
        unsafe {
            (*v.Anonymous.Anonymous).vt = vt;
        }
        f(&mut v);
        Var(v)
    }
    pub fn from_i32(x: i32) -> Var {
        Var::set(VT_I4, |v| unsafe { (*v.Anonymous.Anonymous).Anonymous.lVal = x })
    }
    pub fn from_bool(x: bool) -> Var {
        Var::set(VT_BOOL, |v| unsafe {
            (*v.Anonymous.Anonymous).Anonymous.boolVal = windows::Win32::Foundation::VARIANT_BOOL(if x { -1 } else { 0 })
        })
    }
    pub fn from_str(s: &str) -> Var {
        Var::set(VT_BSTR, |v| unsafe { (*v.Anonymous.Anonymous).Anonymous.bstrVal = ManuallyDrop::new(BSTR::from(s)) })
    }
    /// VT_ARRAY|VT_I4 vector (runtime ids).
    pub fn from_i32s(xs: &[i32]) -> Var {
        unsafe {
            let sa = SafeArrayCreateVector(VT_I4, 0, xs.len() as u32);
            if !sa.is_null() {
                std::ptr::copy_nonoverlapping(xs.as_ptr(), (*sa).pvData as *mut i32, xs.len());
            }
            Var::set(VARENUM(VT_ARRAY.0 | VT_I4.0), |v| (*v.Anonymous.Anonymous).Anonymous.parray = sa)
        }
    }
    pub fn bool(&self) -> Option<bool> {
        (self.vt() == VT_BOOL.0).then(|| unsafe { self.0.Anonymous.Anonymous.Anonymous.boolVal.0 != 0 })
    }
    pub fn i32(&self) -> Option<i32> {
        unsafe {
            let a = &self.0.Anonymous.Anonymous.Anonymous;
            match self.vt() {
                x if x == VT_I4.0 || x == VT_INT.0 => Some(a.lVal),
                x if x == VT_UI4.0 => Some(a.ulVal as i32),
                x if x == VT_I2.0 => Some(a.iVal as i32),
                _ => None,
            }
        }
    }
    pub fn f64(&self) -> Option<f64> {
        unsafe {
            let a = &self.0.Anonymous.Anonymous.Anonymous;
            match self.vt() {
                x if x == VT_R8.0 => Some(a.dblVal),
                x if x == VT_R4.0 => Some(a.fltVal as f64),
                _ => self.i32().map(|i| i as f64),
            }
        }
    }
    pub fn string(&self) -> Option<String> {
        (self.vt() == VT_BSTR.0).then(|| unsafe { self.0.Anonymous.Anonymous.Anonymous.bstrVal.to_string() })
    }
    pub fn i32s(&self) -> Vec<i32> {
        if self.vt() != VT_ARRAY.0 | VT_I4.0 {
            return Vec::new();
        }
        unsafe { sa_i32s(self.0.Anonymous.Anonymous.Anonymous.parray) }
    }
}

/// Copy a one-dimensional i32 SAFEARRAY (not freed).
pub unsafe fn sa_i32s(sa: *mut SAFEARRAY) -> Vec<i32> {
    if sa.is_null() {
        return Vec::new();
    }
    unsafe {
        let n = (*sa).rgsabound[0].cElements as usize;
        let p = (*sa).pvData as *const i32;
        if p.is_null() { Vec::new() } else { std::slice::from_raw_parts(p, n).to_vec() }
    }
}

/// Take ownership of a returned SAFEARRAY of i32 (runtime id) and free it.
pub unsafe fn take_i32s(sa: *mut SAFEARRAY) -> Vec<i32> {
    unsafe {
        let v = sa_i32s(sa);
        if !sa.is_null() {
            let _ = SafeArrayDestroy(sa);
        }
        v
    }
}

pub fn cached(e: &IUIAutomationElement, id: UIA_PROPERTY_ID) -> Option<Var> {
    unsafe { e.GetCachedPropertyValue(id).ok().map(Var) }
}

/// Cheap liveness probe before any UIA call: WM_NULL with SMTO_ABORTIFHUNG.
/// A window whose UI thread does not answer within `ms` would only make the
/// UIA call wait for the full transaction timeout.
pub fn responsive(hwnd: isize, ms: u32) -> bool {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL};
    let mut r = 0usize;
    unsafe { SendMessageTimeoutW(wm_core::win::hwnd(hwnd), WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, ms, Some(&mut r)) }.0 != 0
}

pub const PROBE_MS: u32 = 250;

/// Element gone (UIA_E_ELEMENTNOTAVAILABLE, RPC server unavailable / disconnected).
pub fn is_dead(e: &windows::core::Error) -> bool {
    let c = e.code().0 as u32;
    c == UIA_E_ELEMENTNOTAVAILABLE || c == 0x800706BA || c == 0x80010108
}
