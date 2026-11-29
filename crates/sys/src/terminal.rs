//! Persistent hidden PowerShell sessions.
//!
//! Each session is one hidden PowerShell process running a small host loop
//! (BOOTSTRAP). Commands arrive on stdin as `RUN <id> <base64 utf-8>` and are
//! run with `[powershell]::Create()` on one long-lived runspace, dot-sourced
//! at global scope, so cwd, variables, functions and modules persist. All
//! streams are merged in order (`*>&1 | Out-String -Stream`) and written to
//! stdout line by line while the command runs; a unique sentinel line ends
//! each command with its status. `STOP` on stdin calls PowerShell.Stop() on
//! the running pipeline (the Ctrl+C equivalent; it also stops native child
//! processes started by the pipeline). If a pipeline refuses to stop within
//! 2 s, the session process tree is killed and the session is dropped.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::{Condvar, Mutex};

use crate::job::Job;

const BOOTSTRAP: &str = r#"$ErrorActionPreference='Continue'
$__u=New-Object System.Text.UTF8Encoding $false
[Console]::OutputEncoding=$__u; $OutputEncoding=$__u
$__o=[Console]::Out; $__i=New-Object System.IO.StreamReader([Console]::OpenStandardInput(), $__u)
$__rs=[runspacefactory]::CreateRunspace(); $__rs.Open()
$__w=[powershell]::Create(); $__w.Runspace=$__rs
[void]$__w.AddScript('$null=Get-Date; $null=Get-Location; $null=Get-ChildItem -LiteralPath $env:USERPROFILE | Select-Object -First 1 | Out-String'); [void]$__w.Invoke(); $__w.Dispose()
$__o.WriteLine([char]1+'WMCPREADY'); $__o.Flush()
$__wrap='$global:LASTEXITCODE=0; $__wmcp_ec=$Error.Count; try { . ([scriptblock]::Create($__wmcp_src)) *>&1 | Out-String -Stream -Width 250 } catch { $_ | Out-String -Stream -Width 250 }; [string][char]1+"WMCPSTAT $LASTEXITCODE $($Error.Count - $__wmcp_ec)"'
$__pend=$__i.ReadLineAsync(); $__eof=$false
while (-not $__eof) {
  $__l=$__pend.GetAwaiter().GetResult()
  if ($null -eq $__l -or $__l -eq 'EXIT') { break }
  $__pend=$__i.ReadLineAsync()
  if (-not $__l.StartsWith('RUN ')) { continue }
  $__p=$__l.Split(' '); $__id=$__p[1]
  $__rs.SessionStateProxy.SetVariable('__wmcp_src',[System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($__p[2])))
  $__ps=[powershell]::Create(); $__ps.Runspace=$__rs; [void]$__ps.AddScript($__wrap,$false)
  $__in=New-Object 'System.Management.Automation.PSDataCollection[psobject]'; $__in.Complete()
  $__out=New-Object 'System.Management.Automation.PSDataCollection[psobject]'
  $__ar=$__ps.BeginInvoke($__in,$__out); $__n=0; $__st='ok'
  while ($true) {
    $__d=$__ar.AsyncWaitHandle.WaitOne(10)
    while ($__n -lt $__out.Count) { $__o.WriteLine([string]$__out[$__n]); $__n++ }
    $__o.Flush()
    if ($__d) { break }
    if ($__pend.IsCompleted) {
      $__c=$__pend.Result
      if ($null -eq $__c) { $__eof=$true } else { $__pend=$__i.ReadLineAsync() }
      if ($__eof -or $__c -eq 'STOP') { $__st='stopped'; [void]$__ps.BeginStop($null,$null) }
    }
  }
  try { [void]$__ps.EndInvoke($__ar) } catch { if ($__st -ne 'stopped') { $__x=$_.Exception; if ($__x.InnerException) { $__x=$__x.InnerException }; $__o.WriteLine($__x.Message) } }
  while ($__n -lt $__out.Count) { $__o.WriteLine([string]$__out[$__n]); $__n++ }
  foreach ($__e in $__ps.Streams.Error) { $__o.WriteLine(($__e | Out-String).TrimEnd()) }
  $__ps.Dispose()
  $__o.WriteLine([char]1+'WMCPEND '+$__id+' '+$__st); $__o.Flush()
}
"#;

#[derive(Default)]
struct State {
    /// Output not yet returned to the caller.
    pending: String,
    busy: bool,
    /// Id of the running (or last) command.
    cur: u64,
    /// System time (FILETIME, 100 ns) when the running command was sent.
    started_ft: i64,
    /// Exit status of the last finished command.
    last_code: Option<i32>,
    stat: Option<(i32, u32)>,
    /// The last command finished and its completion has not been reported yet.
    finished_unreported: bool,
    ready: bool,
    alive: bool,
}

struct Session {
    name: Mutex<String>,
    pid: u32,
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    job: Option<Job>,
    st: Mutex<State>,
    cv: Condvar,
}

impl Session {
    fn name(&self) -> String {
        self.name.lock().clone()
    }
    fn send(&self, line: &str) -> anyhow::Result<()> {
        let mut w = self.stdin.lock();
        w.write_all(line.as_bytes())?;
        w.write_all(b"\n")?;
        w.flush()?;
        Ok(())
    }
    fn kill_tree(&self) {
        match &self.job {
            Some(j) => j.terminate(),
            None => {
                let _ = self.child.lock().kill();
            }
        }
    }
}

fn on_line(s: &Session, line: &str) {
    let mut st = s.st.lock();
    if let Some(rest) = line.strip_prefix('\u{1}') {
        if rest == "WMCPREADY" {
            st.ready = true;
        } else if let Some(r) = rest.strip_prefix("WMCPSTAT ") {
            let mut it = r.split(' ');
            let code = it.next().and_then(|x| x.trim().parse::<i64>().ok()).unwrap_or(0) as i32;
            let errs = it.next().and_then(|x| x.trim().parse::<u32>().ok()).unwrap_or(0);
            st.stat = Some((code, errs));
        } else if let Some(r) = rest.strip_prefix("WMCPEND ") {
            let mut it = r.split(' ');
            let id: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            let status = it.next().unwrap_or("ok").trim();
            if id == st.cur {
                st.busy = false;
                st.finished_unreported = true;
                st.last_code = Some(match (status, st.stat.take()) {
                    ("stopped", _) => 130,
                    (_, Some((c, _))) if c != 0 => c,
                    (_, Some((_, e))) if e > 0 => 1,
                    (_, Some(_)) => 0,
                    (_, None) => 1,
                });
            }
        } else {
            st.pending.push_str(line);
            st.pending.push('\n');
        }
    } else {
        st.pending.push_str(line);
        st.pending.push('\n');
    }
    drop(st);
    s.cv.notify_all();
}

fn reader<R: std::io::Read + Send + 'static>(s: Arc<Session>, r: R, is_stdout: bool) {
    std::thread::spawn(move || {
        let mut br = BufReader::new(r);
        let mut buf = Vec::with_capacity(256);
        loop {
            buf.clear();
            match br.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    on_line(&s, line.trim_end_matches(['\n', '\r']));
                }
            }
        }
        if is_stdout {
            let mut st = s.st.lock();
            st.alive = false;
            st.busy = false;
            drop(st);
            s.cv.notify_all();
        }
    });
}

fn spawn_session(name: &str) -> anyhow::Result<Arc<Session>> {
    let (mut child, job) = crate::shell::spawn_shell(BOOTSTRAP)?;
    let stdin = child.stdin.take().unwrap();
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let s = Arc::new(Session {
        name: Mutex::new(name.to_string()),
        pid: child.id(),
        child: Mutex::new(child),
        stdin: Mutex::new(stdin),
        job,
        st: Mutex::new(State { alive: true, ..Default::default() }),
        cv: Condvar::new(),
    });
    reader(s.clone(), out, true);
    reader(s.clone(), err, false);
    Ok(s)
}

fn sessions() -> &'static Mutex<HashMap<String, Arc<Session>>> {
    static S: OnceLock<Mutex<HashMap<String, Arc<Session>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A pre-spawned session process waiting to be given a name.
fn standby() -> &'static Mutex<Option<Arc<Session>>> {
    static S: OnceLock<Mutex<Option<Arc<Session>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

fn refill_standby() {
    if standby().lock().is_some() {
        return;
    }
    if let Ok(s) = spawn_session("") {
        let mut g = standby().lock();
        if g.is_none() {
            *g = Some(s);
        } else {
            s.kill_tree();
        }
    }
}

/// Pre-spawn one session process so the first `run` of a new session is warm.
pub fn warm_up() {
    refill_standby();
}

fn key(session: &str) -> String {
    let s = session.trim();
    if s.is_empty() { "default".into() } else { s.to_string() }
}

fn get(session: &str) -> Option<Arc<Session>> {
    let k = key(session);
    let mut m = sessions().lock();
    if let Some(s) = m.get(&k) {
        if s.st.lock().alive {
            return Some(s.clone());
        }
        m.remove(&k);
    }
    None
}

fn get_or_create(session: &str) -> anyhow::Result<Arc<Session>> {
    if let Some(s) = get(session) {
        return Ok(s);
    }
    let k = key(session);
    let warm = standby().lock().take().filter(|s| s.st.lock().alive);
    let s = match warm {
        Some(w) => {
            *w.name.lock() = k.clone();
            w
        }
        None => spawn_session(&k)?,
    };
    Ok(register(k, s))
}

fn register(k: String, s: Arc<Session>) -> Arc<Session> {
    std::thread::spawn(refill_standby);
    sessions().lock().insert(k, s.clone());
    s
}

fn now_filetime() -> i64 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    (d.as_nanos() / 100) as i64 + 116_444_736_000_000_000 - 10_000 // 1 ms slack
}

fn next_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

fn take_output(st: &mut State) -> String {
    let mut s = std::mem::take(&mut st.pending);
    while s.ends_with('\n') {
        s.pop();
    }
    s
}

/// Run `command` in session `session` (created on first use). Returns
/// (output, exit code, timed_out). Exit code: $LASTEXITCODE if non-zero,
/// else 1 if the command added errors, else 0; 130 if stopped; -1 while
/// still running (timed_out = true, the command keeps running; use `read`).
pub fn run(session: &str, command: &str, timeout_ms: u64) -> anyhow::Result<(String, i32, bool)> {
    let s = get_or_create(session)?;
    let id = next_id();
    {
        let mut st = s.st.lock();
        if st.busy {
            anyhow::bail!(
                "Session '{}' is still running a command; use read to get its output or interrupt to stop it.",
                s.name()
            );
        }
        st.pending.clear();
        st.busy = true;
        st.cur = id;
        st.started_ft = now_filetime();
        st.stat = None;
        st.finished_unreported = false;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(command.as_bytes());
    if let Err(e) = s.send(&format!("RUN {id} {b64}")) {
        s.st.lock().busy = false;
        anyhow::bail!("Session '{}' is not running ({e}); it will be restarted on the next call.", s.name());
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let mut st = s.st.lock();
    while st.busy && st.alive {
        if s.cv.wait_until(&mut st, deadline).timed_out() {
            break;
        }
    }
    if !st.alive && st.busy {
        st.busy = false;
    }
    let out = take_output(&mut st);
    if st.busy {
        return Ok((out, -1, true));
    }
    st.finished_unreported = false;
    let code = if st.alive { st.last_code.unwrap_or(1) } else { 1 };
    Ok((out, code, false))
}

/// New output since the last run/read, waiting up to `wait_ms` for some to
/// arrive (returns as soon as there is output or the command finishes).
/// A status line is appended: "[still running]" or "[finished, exit code N]".
pub fn read(session: &str, wait_ms: u64) -> anyhow::Result<String> {
    let Some(s) = get(session) else { anyhow::bail!("No terminal session named '{}'.", key(session)) };
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut st = s.st.lock();
    while st.pending.is_empty() && st.busy && st.alive {
        if s.cv.wait_until(&mut st, deadline).timed_out() {
            break;
        }
    }
    // Collect a little more if the command is streaming quickly.
    if st.busy && !st.pending.is_empty() {
        let soon = (Instant::now() + Duration::from_millis(20)).min(deadline.max(Instant::now()));
        while st.busy {
            if s.cv.wait_until(&mut st, soon).timed_out() {
                break;
            }
        }
    }
    let mut out = take_output(&mut st);
    let status = if st.busy {
        "[still running]".to_string()
    } else if st.finished_unreported {
        st.finished_unreported = false;
        format!("[finished, exit code {}]", st.last_code.unwrap_or(1))
    } else if !st.alive {
        "[session ended]".to_string()
    } else if out.is_empty() {
        "(no new output)".to_string()
    } else {
        String::new()
    };
    if !status.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&status);
    }
    Ok(out)
}

/// Stop the running pipeline (PowerShell.Stop(), the Ctrl+C equivalent).
/// If it does not stop within 2 s the session's process tree is killed and
/// the session is removed (state lost).
pub fn interrupt(session: &str) -> anyhow::Result<String> {
    let Some(s) = get(session) else { anyhow::bail!("No terminal session named '{}'.", key(session)) };
    if !s.st.lock().busy {
        return Ok(format!("Session '{}' is idle; nothing to interrupt.", s.name()));
    }
    // Native programs started by this command are killed first (PowerShell's
    // Stop() only stops waiting for them); processes started by earlier
    // commands (e.g. Start-Process notepad) are left alone.
    let since = s.st.lock().started_ft;
    for p in crate::process::descendants(s.pid) {
        if p.create >= since && !p.name.eq_ignore_ascii_case("conhost.exe") {
            crate::process::terminate(p.pid);
        }
    }
    let _ = s.send("STOP");
    let deadline = Instant::now() + Duration::from_millis(2000);
    let mut st = s.st.lock();
    while st.busy && st.alive {
        if s.cv.wait_until(&mut st, deadline).timed_out() {
            break;
        }
    }
    if !st.busy {
        let out = take_output(&mut st);
        st.finished_unreported = false;
        let tail = if out.is_empty() { String::new() } else { format!("\n{out}") };
        return Ok(format!("Interrupted the running command in session '{}'.{tail}", s.name()));
    }
    drop(st);
    s.kill_tree();
    sessions().lock().remove(&s.name());
    Ok(format!(
        "Session '{}' did not stop within 2 s; its process tree was killed and the session was reset (state lost).",
        s.name()
    ))
}

/// (name, pid, busy) for every live session.
pub fn list() -> Vec<(String, u32, bool)> {
    let m = sessions().lock();
    let mut v: Vec<(String, u32, bool)> = m
        .values()
        .filter_map(|s| {
            let st = s.st.lock();
            st.alive.then(|| (s.name(), s.pid, st.busy))
        })
        .collect();
    v.sort();
    v
}

/// Close a session. An idle session exits cleanly (apps it started keep
/// running); a busy one has its process tree killed.
pub fn close(session: &str) -> anyhow::Result<String> {
    let k = key(session);
    let Some(s) = sessions().lock().remove(&k) else { anyhow::bail!("No terminal session named '{k}'.") };
    let busy = s.st.lock().busy;
    if busy {
        s.kill_tree();
    } else {
        let _ = s.send("EXIT");
        let mut c = s.child.lock();
        if !crate::job::wait_child(&c, 500) {
            let _ = c.kill();
        }
    }
    Ok(format!("Closed terminal session '{k}'{}.", if busy { " (running command killed)" } else { "" }))
}

/// Wait until the session host is initialised (used by benchmarks).
pub fn wait_ready(session: &str, timeout_ms: u64) -> bool {
    let Ok(s) = get_or_create(session) else { return false };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut st = s.st.lock();
    while !st.ready && st.alive {
        if s.cv.wait_until(&mut st, deadline).timed_out() {
            break;
        }
    }
    st.ready
}
