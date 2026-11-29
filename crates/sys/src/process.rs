//! Process tool: one NtQuerySystemInformation(SystemProcessInformation)
//! call gives every process's image name, working set and CPU times; CPU% is
//! the delta against a cached previous sample (or a 100 ms double sample).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, buf: *mut core::ffi::c_void, len: u32, ret: *mut u32) -> i32;
}

#[derive(Clone, Debug)]
pub(crate) struct Proc {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub create: i64,
    /// user + kernel, 100 ns units.
    pub cpu: u64,
    pub ws: u64,
}

/// x64 SYSTEM_PROCESS_INFORMATION offsets.
pub(crate) fn snapshot() -> Vec<Proc> {
    let mut buf: Vec<u64> = vec![0; 256 * 1024];
    loop {
        let mut ret = 0u32;
        let st = unsafe { NtQuerySystemInformation(5, buf.as_mut_ptr() as *mut _, (buf.len() * 8) as u32, &mut ret) };
        if st == 0xC000_0004u32 as i32 {
            buf.resize((ret as usize / 8 + 8192).max(buf.len() * 2), 0);
            continue;
        }
        if st < 0 {
            return vec![];
        }
        break;
    }
    let base = buf.as_ptr() as *const u8;
    let mut out = Vec::with_capacity(400);
    let mut off = 0usize;
    unsafe {
        loop {
            let p = base.add(off);
            let rd = |o: usize| (p.add(o) as *const u64).read_unaligned();
            let next = (p as *const u32).read_unaligned() as usize;
            let len = (p.add(56) as *const u16).read_unaligned() as usize;
            let sptr = rd(64) as *const u16;
            let pid = rd(80) as u32;
            let name = if sptr.is_null() || len == 0 {
                if pid == 0 { "System Idle Process".to_string() } else { "System".to_string() }
            } else {
                String::from_utf16_lossy(std::slice::from_raw_parts(sptr, len / 2))
            };
            out.push(Proc { pid, ppid: rd(88) as u32, name, create: rd(32) as i64, cpu: rd(40) + rd(48), ws: rd(144) });
            if next == 0 {
                break;
            }
            off += next;
        }
    }
    out
}

type CpuMap = HashMap<(u32, i64), u64>;

/// Recent samples (oldest first), kept warm by a background sampler for 30 s
/// after the last list() so a call costs one snapshot instead of 100 ms.
fn history() -> &'static Mutex<std::collections::VecDeque<(Instant, Arc<CpuMap>)>> {
    static S: OnceLock<Mutex<std::collections::VecDeque<(Instant, Arc<CpuMap>)>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
}

static LAST_USE: Mutex<Option<Instant>> = Mutex::new(None);
static SAMPLER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn cpu_map(p: &[Proc]) -> Arc<CpuMap> {
    Arc::new(p.iter().map(|p| ((p.pid, p.create), p.cpu)).collect())
}

fn push_sample(at: Instant, m: Arc<CpuMap>) {
    let mut h = history().lock();
    h.push_back((at, m));
    while h.len() > 1 && h.front().is_some_and(|(t, _)| t.elapsed() > Duration::from_secs(5)) {
        h.pop_front();
    }
    while h.len() > 16 {
        h.pop_front();
    }
}

fn ensure_sampler() {
    *LAST_USE.lock() = Some(Instant::now());
    if SAMPLER.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_millis(500));
            if LAST_USE.lock().is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
                break;
            }
            let p = snapshot();
            push_sample(Instant::now(), cpu_map(&p));
        }
        SAMPLER.store(false, std::sync::atomic::Ordering::SeqCst);
    });
}

fn ncpu() -> f64 {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64
}

/// Processes with CPU% (share of the whole machine, like Task Manager),
/// measured against the newest cached sample that is >= 200 ms old (< 5 s),
/// else a 100 ms double sample.
pub(crate) fn sample_with_cpu() -> Vec<(Proc, f64)> {
    ensure_sampler();
    let base = {
        let h = history().lock();
        h.iter()
            .rev()
            .find(|(t, _)| (Duration::from_millis(200)..Duration::from_secs(5)).contains(&t.elapsed()))
            .map(|(t, m)| (*t, m.clone()))
    };
    let (t0, base) = match base {
        Some(b) => b,
        None => {
            let t = Instant::now();
            let m = cpu_map(&snapshot());
            std::thread::sleep(Duration::from_millis(100));
            (t, m)
        }
    };
    let now = Instant::now();
    let procs = snapshot();
    let wall = (now - t0).as_secs_f64() * 1e7 * ncpu();
    let out: Vec<(Proc, f64)> = procs
        .iter()
        .map(|p| {
            let d = base.get(&(p.pid, p.create)).map(|&c| p.cpu.saturating_sub(c)).unwrap_or(0);
            (p.clone(), if wall > 0.0 { (d as f64 / wall * 100.0).min(100.0) } else { 0.0 })
        })
        .collect();
    push_sample(now, cpu_map(&procs));
    out
}

/// All descendants of `root` (by parent pid, created after their parent).
pub(crate) fn descendants(root: u32) -> Vec<Proc> {
    let all = snapshot();
    let mut out: Vec<Proc> = Vec::new();
    let mut frontier = vec![(root, all.iter().find(|p| p.pid == root).map_or(0, |p| p.create))];
    while let Some((pid, created)) = frontier.pop() {
        for p in all.iter().filter(|p| p.ppid == pid && p.pid != pid && p.create >= created) {
            if !out.iter().any(|o| o.pid == p.pid) {
                out.push(p.clone());
                frontier.push((p.pid, p.create));
            }
        }
    }
    out
}

/// Terminate one process by pid (used for interrupt cleanup).
pub(crate) fn terminate(pid: u32) -> bool {
    kill_pid(pid).is_ok()
}

fn matches_filter(q: &str, name: &str) -> bool {
    let q = q.trim().to_lowercase();
    let n = name.to_lowercase();
    let stem = n.strip_suffix(".exe").unwrap_or(&n);
    let qs = q.strip_suffix(".exe").unwrap_or(&q);
    n.contains(qs) || wm_core::fuzzy::score(qs, stem) >= 75
}

/// `tabulate(tablefmt="simple")`: numeric columns right-aligned, text left.
pub(crate) fn tabulate(headers: &[&str], rows: &[Vec<String>], right: &[bool]) -> String {
    let w: Vec<usize> = (0..headers.len())
        .map(|i| rows.iter().map(|r| r[i].chars().count()).chain([headers[i].chars().count()]).max().unwrap_or(0))
        .collect();
    let cell = |s: &str, i: usize| {
        let pad = w[i] - s.chars().count();
        if right[i] { format!("{}{s}", " ".repeat(pad)) } else { format!("{s}{}", " ".repeat(pad)) }
    };
    let line = |cells: Vec<String>| cells.join("  ").trim_end().to_string();
    let mut out = vec![
        line(headers.iter().enumerate().map(|(i, h)| cell(h, i)).collect()),
        line(w.iter().map(|&n| "-".repeat(n)).collect()),
    ];
    for r in rows {
        out.push(line(r.iter().enumerate().map(|(i, c)| cell(c, i)).collect()));
    }
    out.join("\n")
}

/// list: real CPU% (two samples 100 ms apart, or delta from a cached previous
/// sample if < 5 s old), memory MB; filter by name (substring/fuzzy); sort
/// memory|cpu|name; limit. kill: by pid or exact image name; force flag.
pub fn list(name: Option<&str>, sort_by: &str, limit: usize) -> anyhow::Result<String> {
    let mut v: Vec<(Proc, f64)> = sample_with_cpu().into_iter().filter(|(p, _)| p.pid != 0).collect();
    if let Some(q) = name.map(str::trim).filter(|q| !q.is_empty()) {
        v.retain(|(p, _)| matches_filter(q, &p.name));
    }
    match sort_by.trim().to_ascii_lowercase().as_str() {
        "cpu" => v.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.0.ws.cmp(&a.0.ws))),
        "name" => v.sort_by(|a, b| a.0.name.to_lowercase().cmp(&b.0.name.to_lowercase()).then(a.0.pid.cmp(&b.0.pid))),
        _ => v.sort_by(|a, b| b.0.ws.cmp(&a.0.ws)),
    }
    v.truncate(limit.max(1));
    if v.is_empty() {
        let m = name.map(|n| format!(" matching {n}")).unwrap_or_default();
        return Ok(format!("No processes found{m}."));
    }
    let rows: Vec<Vec<String>> = v
        .iter()
        .map(|(p, c)| vec![p.pid.to_string(), p.name.clone(), format!("{c:.1}%"), format!("{:.1} MB", p.ws as f64 / 1048576.0)])
        .collect();
    Ok(format!(
        "Processes ({} shown):\n{}",
        rows.len(),
        tabulate(&["PID", "Name", "CPU%", "Memory"], &rows, &[true, false, false, false])
    ))
}

fn kill_pid(pid: u32) -> Result<(), String> {
    if pid == std::process::id() {
        return Err(format!("Refusing to kill PID {pid}: it is the MCP server itself."));
    }
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, false, pid).map_err(|e| {
            if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                format!("Access denied to kill PID {pid}. Try running as administrator.")
            } else if e.code() == ERROR_INVALID_PARAMETER.to_hresult() {
                format!("No process with PID {pid} found.")
            } else {
                format!("Failed to kill PID {pid}: {}", e.message())
            }
        })?;
        let r = TerminateProcess(h, 1);
        let _ = CloseHandle(h);
        r.map_err(|e| {
            if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                format!("Access denied to kill PID {pid}. Try running as administrator.")
            } else {
                format!("Failed to kill PID {pid}: {}", e.message())
            }
        })
    }
}

pub fn kill(pid: Option<u32>, name: Option<&str>, force: bool) -> anyhow::Result<String> {
    let verb = if force { "Force killed" } else { "Terminated" };
    if let Some(pid) = pid {
        let pname = snapshot().into_iter().find(|p| p.pid == pid).map(|p| p.name);
        let Some(pname) = pname else { return Ok(format!("No process with PID {pid} found.")) };
        return Ok(match kill_pid(pid) {
            Ok(()) => format!("{verb}: {pname} (PID {pid})"),
            Err(e) => e,
        });
    }
    let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok("Error: Provide either pid or name parameter for kill mode.".into());
    };
    let want = n.to_lowercase();
    let want_exe = if want.ends_with(".exe") { want.clone() } else { format!("{want}.exe") };
    let mut done = Vec::new();
    for p in snapshot() {
        let pn = p.name.to_lowercase();
        if p.pid != 0 && (pn == want || pn == want_exe) && kill_pid(p.pid).is_ok() {
            done.push(format!("{} (PID {})", p.name, p.pid));
        }
    }
    Ok(if done.is_empty() {
        format!("No process matching \"{n}\" found or access denied.")
    } else {
        format!("{verb}: {}", done.join(", "))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn table() {
        let rows = vec![vec!["4".into(), "System".into(), "0.1%".into(), "0.1 MB".into()], vec!["12345".into(), "a.exe".into(), "12.0%".into(), "10.0 MB".into()]];
        let t = tabulate(&["PID", "Name", "CPU%", "Memory"], &rows, &[true, false, false, false]);
        assert_eq!(t, "  PID  Name    CPU%   Memory\n-----  ------  -----  -------\n    4  System  0.1%   0.1 MB\n12345  a.exe   12.0%  10.0 MB");
    }
    #[test]
    fn filter() {
        assert!(matches_filter("chrome", "chrome.exe"));
        assert!(matches_filter("CHROM", "chrome.exe"));
        assert!(matches_filter("chorme", "chrome.exe"));
        assert!(!matches_filter("excel", "explorer.exe"));
    }
    #[test]
    fn live_snapshot() {
        let s = snapshot();
        let me = s.iter().find(|p| p.pid == std::process::id()).expect("own process listed");
        assert!(me.name.to_lowercase().ends_with(".exe") && me.ws > 0);
        assert!(s.iter().any(|p| p.name.eq_ignore_ascii_case("explorer.exe")));
    }
}
