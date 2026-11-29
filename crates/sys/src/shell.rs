//! One-shot PowerShell with a warm standby process.
//!
//! A standby is a fresh `pwsh`/`powershell` that has already loaded the
//! runtime and is blocked reading its whole script from stdin. A call hands
//! the script to the standby (fresh-session semantics, like the old
//! per-call spawn) and immediately spawns the next standby in the
//! background, so a call costs the command time plus a few ms.

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;

use crate::job::{Job, wait_child};

pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Bootstrap: UTF-8 output, warm the common cmdlets, then read the whole
/// script (UTF-8 bytes) from stdin and run it dot-sourced at script scope.
/// The exit status follows `pwsh -Command` (0 if the last statement
/// succeeded, else 1; `exit N` wins). A nonce sentinel on stdout/stderr lets
/// the caller return without waiting for the .NET runtime to shut down.
const BOOTSTRAP: &str = r#"$ErrorActionPreference='Continue'
$__u=New-Object System.Text.UTF8Encoding $false
[Console]::OutputEncoding=$__u; $OutputEncoding=$__u
foreach ($__k in 1..3) { . ([scriptblock]::Create("`$null = Get-Date -Format o; `$null = 'x' -replace 'x','y' # $(Get-Random)")) }; Get-Date | Out-Default; Get-Location | Out-Default; Get-ChildItem -LiteralPath $PSHOME | Select-Object -First 2 | Out-Default; 'warm' | Out-Default
[Console]::Out.Write("`n@@NONCE@@R`n"); [Console]::Out.Flush()
$__in=[Console]::OpenStandardInput(); $__ms=New-Object System.IO.MemoryStream; $__in.CopyTo($__ms)
$__src=[System.Text.Encoding]::UTF8.GetString($__ms.ToArray())
Remove-Variable __in,__ms
if ($__src.Trim().Length -eq 0) { exit 0 }
$global:__wmcp_ok=$true
try { . ([scriptblock]::Create($__src + "`n`$global:__wmcp_ok=`$?")) } catch { [Console]::Error.WriteLine($_.ToString()); $global:__wmcp_ok=$false }
$__c = if ($global:__wmcp_ok) { 0 } else { 1 }
[Console]::Out.Write("`n@@NONCE@@:$__c`n"); [Console]::Out.Flush()
[Console]::Error.Write("`n@@NONCE@@`n"); [Console]::Error.Flush()
exit $__c
"#;

fn nonce() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("WMCP{:x}{:x}{:x}", std::process::id(), t as u64, N.fetch_add(1, Ordering::Relaxed))
}

pub(crate) struct ShellExe {
    pub path: PathBuf,
    pub is_pwsh: bool,
}

/// pwsh on the merged PATH, else Windows PowerShell 5.1.
pub(crate) fn shell_exe() -> &'static ShellExe {
    static S: OnceLock<ShellExe> = OnceLock::new();
    S.get_or_init(|| {
        let env = crate::env::merged_env();
        if let Some(p) = crate::env::which(&env, "pwsh.exe") {
            return ShellExe { path: p, is_pwsh: true };
        }
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        ShellExe { path: PathBuf::from(format!("{root}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe")), is_pwsh: false }
    })
}

pub(crate) fn encode_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn home_dir() -> String {
    std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into())
}

/// Hidden PowerShell child with piped stdio, merged env and its own job.
pub(crate) fn spawn_shell(bootstrap: &str) -> anyhow::Result<(Child, Option<Job>)> {
    let exe = shell_exe();
    let mut cmd = Command::new(&exe.path);
    cmd.args(["-NoProfile", "-NonInteractive", "-NoLogo"]);
    if !exe.is_pwsh {
        cmd.args(["-OutputFormat", "Text"]);
    }
    cmd.arg("-EncodedCommand").arg(encode_command(bootstrap));
    cmd.env_clear().envs(crate::env::merged_env());
    cmd.current_dir(home_dir());
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    let child = cmd.spawn().map_err(|e| anyhow::anyhow!("failed to start {}: {e}", exe.path.display()))?;
    let job = Job::for_child(&child);
    Ok((child, job))
}

struct Standby {
    child: Child,
    job: Option<Job>,
    nonce: String,
}

fn spawn_standby() -> anyhow::Result<Standby> {
    let nonce = nonce();
    let (child, job) = spawn_shell(&BOOTSTRAP.replace("@@NONCE@@", &nonce))?;
    Ok(Standby { child, job, nonce })
}

fn pool() -> &'static Mutex<std::collections::VecDeque<Standby>> {
    static S: OnceLock<Mutex<std::collections::VecDeque<Standby>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
}

/// Standby processes kept ready (env WINMCP_PS_STANDBY, 1..=4, default 2 so
/// back-to-back calls stay warm while the next one boots).
fn pool_size() -> usize {
    wm_core::util::env_u64("WINMCP_PS_STANDBY", 2).clamp(1, 4) as usize
}

static REFILLING: AtomicBool = AtomicBool::new(false);

fn refill() {
    if REFILLING.swap(true, Ordering::SeqCst) {
        return;
    }
    while pool().lock().len() < pool_size() {
        match spawn_standby() {
            Ok(sb) => pool().lock().push_back(sb),
            Err(_) => break,
        }
    }
    REFILLING.store(false, Ordering::SeqCst);
}

/// The oldest (most booted) standby, waiting briefly for one that is being
/// spawned right now (a booting standby is always ahead of a cold spawn).
fn take_standby() -> Option<Standby> {
    let t0 = Instant::now();
    loop {
        while let Some(mut sb) = pool().lock().pop_front() {
            if matches!(sb.child.try_wait(), Ok(None)) {
                return Some(sb);
            }
        }
        if !REFILLING.load(Ordering::SeqCst) || t0.elapsed() > Duration::from_millis(500) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Pre-spawn the standby process (call at startup on a background thread).
pub fn warm_up() {
    refill();
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn tidy(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b).replace("\r\n", "\n");
    s.trim_end_matches(['\n', '\r', ' ']).to_string()
}

/// Run `command` in a fresh PowerShell (warm standby). Returns
/// (stdout, stderr, exit code). On timeout the whole process tree is killed
/// (job object), stdout so far is kept and stderr says it timed out.
pub fn powershell(command: &str, timeout_ms: u64, cwd: Option<&str>) -> anyhow::Result<(String, String, i32)> {
    let dbg = std::env::var_os("WINMCP_PS_DEBUG").is_some();
    let t_start = Instant::now();
    let sb = match take_standby() {
        Some(s) => s,
        None => spawn_standby()?,
    };
    let t_take = t_start.elapsed().as_secs_f64() * 1000.0;
    // Refill after this call returns (avoids a booting pwsh competing for CPU
    // with the command); the pool keeps a second standby for back-to-back calls.
    struct Refill;
    impl Drop for Refill {
        fn drop(&mut self) {
            std::thread::spawn(refill);
        }
    }
    let _refill = Refill;
    let Standby { mut child, job, nonce } = sb;
    let mut script = String::with_capacity(command.len() + 128);
    if let Some(d) = cwd.map(str::trim).filter(|d| !d.is_empty()) {
        if !std::path::Path::new(d).is_dir() {
            let _ = child.kill();
            return Ok((String::new(), format!("Working directory does not exist: {d}"), 1));
        }
        script.push_str(&format!(
            "Set-Location -LiteralPath {q}; [Environment]::CurrentDirectory={q}\n",
            q = ps_quote(d)
        ));
    }
    script.push_str(command);
    let mut stdin = child.stdin.take().unwrap();
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let (tx, rx) = crossbeam_like::channel();
    let (m_out, m_err) = (format!("\n{nonce}:").into_bytes(), format!("\n{nonce}\n").into_bytes());
    let tx2 = tx.clone();
    std::thread::spawn(move || {
        let r = read_until_marker(out, &m_out, true);
        let _ = tx.send((0usize, r));
    });
    std::thread::spawn(move || {
        let r = read_until_marker(err, &m_err, false);
        let _ = tx2.send((1usize, r));
    });
    let _ = stdin.write_all(script.as_bytes());
    drop(stdin);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let mut res: [Option<(Vec<u8>, Option<i32>)>; 2] = [None, None];
    let mut timed_out = false;
    while res.iter().any(Option::is_none) {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Some((i, r)) => res[i] = Some(r),
            None => {
                timed_out = true;
                break;
            }
        }
    }
    if timed_out {
        match &job {
            Some(j) => j.terminate(),
            None => {
                let _ = child.kill();
            }
        }
        let _ = wait_child(&child, 2000);
        // Grandchildren may inherit the pipes and keep them open; bound the drain.
        let drain = Instant::now() + Duration::from_millis(500);
        while res.iter().any(Option::is_none) {
            match rx.recv_timeout(drain.saturating_duration_since(Instant::now())) {
                Some((i, r)) => res[i] = Some(r),
                None => break,
            }
        }
    }
    let [o, e] = res;
    let (mut ob, ocode) = o.unwrap_or_default();
    let ready = format!("\n{nonce}R\n").into_bytes();
    if let Some(p) = find(&ob, &ready) {
        ob.drain(..p + ready.len());
    }
    if dbg {
        eprintln!("[ps] take {t_take:.1} ms, total {:.1} ms", t_start.elapsed().as_secs_f64() * 1000.0);
    }
    let stdout = tidy(&ob);
    let mut stderr = tidy(&e.map(|x| x.0).unwrap_or_default());
    if timed_out {
        if !stderr.is_empty() {
            stderr.push('\n');
        }
        stderr.push_str(&format!("Command execution timed out after {:.1} s", timeout_ms as f64 / 1000.0));
        return Ok((stdout, stderr, 1));
    }
    let code = match ocode {
        Some(c) => c,
        // `exit N` (no sentinel): the process is exiting; take its code.
        None => {
            let _ = wait_child(&child, deadline.saturating_duration_since(Instant::now()).as_millis() as u64 + 1);
            child.try_wait().ok().flatten().and_then(|s| s.code()).unwrap_or(1)
        }
    };
    Ok((stdout, stderr, code))
}

/// Read until EOF or until the buffer ends with the sentinel (stdout's
/// carries ":<code>\n" after the marker). Returns (data without sentinel, code).
fn read_until_marker(mut r: impl Read, marker: &[u8], with_code: bool) -> (Vec<u8>, Option<i32>) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    loop {
        let n = match r.read(&mut chunk) {
            Ok(0) | Err(_) => return (buf, None),
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        if !buf.ends_with(b"\n") {
            continue;
        }
        let from = buf.len().saturating_sub(marker.len() + 16);
        if let Some(pos) = find(&buf[from..], marker).map(|p| p + from) {
            if !with_code {
                buf.truncate(pos);
                return (buf, Some(0));
            }
            let tail = String::from_utf8_lossy(&buf[pos + marker.len()..]).trim().to_string();
            if let Ok(c) = tail.parse::<i32>() {
                buf.truncate(pos);
                return (buf, Some(c));
            }
        }
    }
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    h.windows(n.len()).position(|w| w == n)
}

/// The PowerShell tool's text: "Response: ...\nStatus Code: N". Unlike the
/// old server, stderr is kept even when stdout is non-empty, and the
/// elevation hint is added for "Access is denied" failures.
pub fn format_result(stdout: &str, stderr: &str, code: i32) -> String {
    let out = match (stdout.is_empty(), stderr.is_empty()) {
        (_, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{stdout}\n{stderr}"),
    };
    let mut s = format!("Response: {out}\nStatus Code: {code}");
    if code != 0 && out.contains("Access is denied") && !crate::is_elevated() {
        s.push_str("\n\nHINT: This command may require an elevated (Administrator) terminal. The Windows-MCP server is currently running at a lower integrity level.");
    }
    s
}

/// Minimal channel with recv_timeout (std mpsc is enough; wrapper keeps the call sites tidy).
mod crossbeam_like {
    use std::sync::mpsc;
    use std::time::Duration;
    pub struct Rx<T>(mpsc::Receiver<T>);
    impl<T> Rx<T> {
        pub fn recv_timeout(&self, d: Duration) -> Option<T> {
            self.0.recv_timeout(d).ok()
        }
    }
    pub fn channel<T>() -> (mpsc::Sender<T>, Rx<T>) {
        let (a, b) = mpsc::channel();
        (a, Rx(b))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quoting_and_format() {
        assert_eq!(ps_quote("it's"), "'it''s'");
        assert_eq!(format_result("a", "b", 0), "Response: a\nb\nStatus Code: 0");
        assert_eq!(format_result("", "e", 1), "Response: e\nStatus Code: 1");
        assert_eq!(tidy(b"x\r\ny\r\n\r\n"), "x\ny");
    }
    #[test]
    fn live_roundtrip() {
        warm_up();
        let (o, e, c) = powershell("Write-Output 'héllo 世界'; [Console]::Error.WriteLine('oops'); exit 3", 20_000, None).unwrap();
        assert_eq!((o.as_str(), e.as_str(), c), ("héllo 世界", "oops", 3));
        assert_eq!(powershell("cmd /c exit 7", 20_000, None).unwrap().2, 1);
        let (o, e, c) = powershell("cmd /c exit 7; 'ok'", 20_000, None).unwrap();
        assert!(o.ends_with("ok") && e.is_empty() && c == 0, "{o:?} {e:?} {c}"); // cmd AutoRun may print a code-page line
        assert_eq!(powershell("Get-Item C:\\nope-wmcp", 20_000, None).unwrap().2, 1);
        let (o, _, c) = powershell("(Get-Location).Path", 20_000, Some("C:\\Windows")).unwrap();
        assert_eq!((o.as_str(), c), ("C:\\Windows", 0));
        let (_, e, c) = powershell("Start-Sleep 5", 300, None).unwrap();
        assert!(e.contains("timed out") && c == 1, "{e}");
    }
}
