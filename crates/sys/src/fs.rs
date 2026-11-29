//! FileSystem tool with the old server's exact wording (spec-tools §1.5).
//! Relative paths resolve from the user's Desktop.

use std::path::{Path, PathBuf};

const MAX_READ_SIZE: u64 = 10 * 1024 * 1024;
const MAX_RESULTS: usize = 500;

fn desktop() -> PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into())).join("Desktop")
}

/// Resolve like `Path.resolve()` against the Desktop: absolute, `.`/`..`
/// collapsed, forward slashes normalised, `~` expanded.
pub(crate) fn resolve_from(base: &Path, p: &str) -> PathBuf {
    let p = p.trim();
    let p = if let Some(rest) = p.strip_prefix('~') {
        format!("{}{}", std::env::var("USERPROFILE").unwrap_or_default(), rest)
    } else {
        p.to_string()
    };
    let pb = PathBuf::from(p.replace('/', "\\"));
    let joined = if pb.is_absolute() { pb } else { base.join(pb) };
    std::path::absolute(&joined).unwrap_or(joined)
}

fn disp(p: &Path) -> String {
    p.display().to_string()
}

fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut o = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            o.push(',');
        }
        o.push(c);
    }
    o
}

pub(crate) fn format_size(n: u64) -> String {
    let f = n as f64;
    if n < 1024 {
        format!("{n} B")
    } else if f < 1024.0 * 1024.0 {
        format!("{:.1} KB", f / 1024.0)
    } else if f < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB", f / 1024.0 / 1024.0)
    } else {
        format!("{:.1} GB", f / 1024.0 / 1024.0 / 1024.0)
    }
}

fn io_err(e: &std::io::Error, what: &str, p: &Path) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        let mut s = format!("Error: Permission denied: {}", disp(p));
        if !crate::is_elevated() {
            s.push_str("\n\nHINT: This operation may require an elevated (Administrator) terminal.");
        }
        s
    } else {
        format!("Error {what}: {e}")
    }
}

/// fnmatch, case-insensitive (Windows normcase): `*`, `?`, `[seq]`, `[!seq]`.
pub(crate) fn fnmatch(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    fn class(p: &[char], c: char) -> Option<(bool, usize)> {
        // returns (matched, length of the class token) or None if not a class
        let mut i = 1;
        let neg = matches!(p.get(1), Some('!'));
        if neg {
            i += 1;
        }
        let start = i;
        let mut hit = false;
        while i < p.len() && (p[i] != ']' || i == start) {
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                if p[i] <= c && c <= p[i + 2] {
                    hit = true;
                }
                i += 3;
            } else {
                if p[i] == c {
                    hit = true;
                }
                i += 1;
            }
        }
        if i >= p.len() {
            return None;
        }
        Some((hit != neg, i + 1))
    }
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ni < n.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some(pi);
                    mark = ni;
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                '[' => {
                    if let Some((ok, len)) = class(&p[pi..], n[ni]) {
                        if ok {
                            pi += len;
                            ni += 1;
                            continue;
                        }
                    } else if n[ni] == '[' {
                        pi += 1;
                        ni += 1;
                        continue;
                    }
                }
                c if c == n[ni] => {
                    pi += 1;
                    ni += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some(s) => {
                pi = s + 1;
                mark += 1;
                ni = mark;
            }
            None => return false,
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Segment glob: `**` matches zero or more path segments.
pub(crate) fn glob_match(pat: &[&str], path: &[&str]) -> bool {
    match pat.first() {
        None => path.is_empty(),
        Some(&"**") => (0..=path.len()).any(|i| glob_match(&pat[1..], &path[i..])),
        Some(seg) => !path.is_empty() && fnmatch(seg, path[0]) && glob_match(&pat[1..], &path[1..]),
    }
}

struct Entry {
    rel: String,
    is_dir: bool,
    size: u64,
}

/// Walk `root` up to `max_depth` (1 = direct children), not following
/// directory symlinks. Stops after `cap` collected entries.
fn walk(root: &Path, max_depth: usize, keep: &mut dyn FnMut(&[&str], bool) -> bool, cap: usize) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, Vec<String>)> = vec![(root.to_path_buf(), vec![])];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let ft = e.file_type().ok();
            let is_link = ft.is_some_and(|t| t.is_symlink());
            let is_dir = ft.is_some_and(|t| t.is_dir()) || (is_link && e.path().is_dir());
            let mut segs = prefix.clone();
            segs.push(name);
            let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
            if keep(&refs, is_dir) {
                let size = if is_dir { 0 } else { e.metadata().map(|m| m.len()).unwrap_or(0) };
                out.push(Entry { rel: segs.join("\\"), is_dir, size });
                if out.len() >= cap {
                    return out;
                }
            }
            if is_dir && !is_link && segs.len() < max_depth {
                stack.push((e.path(), segs));
            }
        }
    }
    out
}

fn sort_entries(v: &mut [Entry], dirs_first: bool) {
    v.sort_by(|a, b| {
        let k = |e: &Entry| (if dirs_first { !e.is_dir } else { false }, e.rel.to_lowercase());
        k(a).cmp(&k(b))
    });
}

fn entry_line(e: &Entry) -> String {
    if e.is_dir { format!("  [DIR ] {}", e.rel) } else { format!("  [FILE] {}  {}", e.rel, format_size(e.size)) }
}

fn local_time(t: std::time::SystemTime) -> String {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let d = match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d,
        Err(_) => return "unknown".into(),
    };
    let ft100 = d.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ft100 as u32, dwHighDateTime: (ft100 >> 32) as u32 };
    let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc).is_err() {
            return "unknown".into();
        }
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", loc.wYear, loc.wMonth, loc.wDay, loc.wHour, loc.wMinute, loc.wSecond)
}

/// Text-mode newline translation for parity with Python: lone "\n" -> "\r\n"
/// (existing "\r\n" kept as is).
fn to_crlf(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + s.len() / 16);
    let mut prev = '\0';
    for c in s.chars() {
        if c == '\n' && prev != '\r' {
            o.push('\r');
        }
        o.push(c);
        prev = c;
    }
    o
}

/// Universal newlines: "\r\n" and lone "\r" -> "\n".
fn from_crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let t = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &t)?;
        } else {
            std::fs::copy(e.path(), &t)?;
        }
    }
    Ok(())
}

fn remove_any(p: &Path) -> std::io::Result<()> {
    let m = std::fs::symlink_metadata(p)?;
    if m.is_dir() && !m.file_type().is_symlink() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) }
}

/// FileSystem tool (spec-tools §1.5 wording). Relative paths resolve from
/// the user's Desktop. Returns the text result (errors are text, "Error: ...").
#[allow(clippy::too_many_arguments)]
pub fn run(
    mode: &str,
    path: &str,
    destination: Option<&str>,
    content: Option<&str>,
    pattern: Option<&str>,
    recursive: bool,
    append: bool,
    overwrite: bool,
    offset: Option<usize>,
    limit: Option<usize>,
) -> String {
    run_in(&desktop(), mode, path, destination, content, pattern, recursive, append, overwrite, offset, limit)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_in(
    base: &Path,
    mode: &str,
    path: &str,
    destination: Option<&str>,
    content: Option<&str>,
    pattern: Option<&str>,
    recursive: bool,
    append: bool,
    overwrite: bool,
    offset: Option<usize>,
    limit: Option<usize>,
) -> String {
    let p = resolve_from(base, path);
    let pattern = pattern.map(str::trim).filter(|s| !s.is_empty());
    match mode.trim().to_ascii_lowercase().as_str() {
        "read" => read(&p, offset, limit),
        "write" => {
            let Some(c) = content else { return "Error: content parameter is required for write mode.".into() };
            write(&p, c, append)
        }
        "copy" | "move" => {
            let Some(d) = destination.map(str::trim).filter(|d| !d.is_empty()) else {
                return format!("Error: destination parameter is required for {} mode.", mode.trim().to_ascii_lowercase());
            };
            let d = resolve_from(base, d);
            if mode.trim().eq_ignore_ascii_case("copy") { copy(&p, &d, overwrite) } else { mv(&p, &d, overwrite) }
        }
        "delete" => delete(&p, recursive),
        "list" => list(&p, pattern, recursive),
        "search" => {
            let Some(pat) = pattern else { return "Error: pattern parameter is required for search mode.".into() };
            search(&p, pat, recursive)
        }
        "info" => info(&p),
        o => format!("Error: Unknown mode: {o}. Use read, write, copy, move, delete, list, search or info."),
    }
}

fn read(p: &Path, offset: Option<usize>, limit: Option<usize>) -> String {
    let Ok(m) = std::fs::metadata(p) else { return format!("Error: File not found: {}", disp(p)) };
    if !m.is_file() {
        return format!("Error: Path is not a file: {}", disp(p));
    }
    if m.len() > MAX_READ_SIZE {
        return format!(
            "Error: File too large ({} bytes). Maximum is 10,485,760 bytes. Use offset/limit parameters or the Shell tool for large files.",
            commas(m.len())
        );
    }
    let bytes = match std::fs::read(p) {
        Ok(b) => b,
        Err(e) => return io_err(&e, "reading file", p),
    };
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF".as_slice()).unwrap_or(&bytes);
    let text = from_crlf(&String::from_utf8_lossy(bytes));
    if offset.is_none() && limit.is_none() {
        return format!("File: {}\n{text}", disp(p));
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total = lines.len();
    let start = offset.unwrap_or(1).max(1) - 1;
    let end = limit.map_or(total, |l| start.saturating_add(l));
    let body: String = lines.iter().skip(start).take(end.saturating_sub(start)).copied().collect();
    format!("File: {}\nLines {}-{} of {total}:\n{body}", disp(p), start + 1, end.min(total))
}

fn write(p: &Path, c: &str, append: bool) -> String {
    if let Some(parent) = p.parent()
        && let Err(e) = std::fs::create_dir_all(parent) {
            return io_err(&e, "writing file", p);
        }
    let data = to_crlf(c);
    let r = if append {
        use std::io::Write;
        std::fs::OpenOptions::new().create(true).append(true).open(p).and_then(|mut f| f.write_all(data.as_bytes()))
    } else {
        std::fs::write(p, data.as_bytes())
    };
    if let Err(e) = r {
        return io_err(&e, "writing file", p);
    }
    let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    format!("{} {} ({} bytes)", if append { "Appended to" } else { "Written to" }, disp(p), commas(size))
}

fn copy(src: &Path, dst: &Path, overwrite: bool) -> String {
    if !src.exists() {
        return format!("Error: Source not found: {}", disp(src));
    }
    if dst.exists() && !overwrite {
        return format!("Error: Destination already exists: {}. Set overwrite=True to replace.", disp(dst));
    }
    if src.is_dir() {
        if dst.exists()
            && let Err(e) = remove_any(dst) {
                return io_err(&e, "copying", dst);
            }
        match copy_dir(src, dst) {
            Ok(()) => format!("Copied directory: {} -> {}", disp(src), disp(dst)),
            Err(e) => io_err(&e, "copying", src),
        }
    } else {
        let target = if dst.is_dir() { dst.join(src.file_name().unwrap_or_default()) } else { dst.to_path_buf() };
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::copy(src, &target) {
            Ok(_) => format!("Copied file: {} -> {}", disp(src), disp(dst)),
            Err(e) => io_err(&e, "copying", src),
        }
    }
}

fn mv(src: &Path, dst: &Path, overwrite: bool) -> String {
    if !src.exists() {
        return format!("Error: Source not found: {}", disp(src));
    }
    if dst.exists() && !overwrite {
        return format!("Error: Destination already exists: {}. Set overwrite=True to replace.", disp(dst));
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if dst.exists()
        && let Err(e) = remove_any(dst) {
            return io_err(&e, "moving", dst);
        }
    let r = std::fs::rename(src, dst).or_else(|e| {
        // Cross-volume: copy then delete.
        if e.raw_os_error() == Some(17) {
            if src.is_dir() { copy_dir(src, dst) } else { std::fs::copy(src, dst).map(|_| ()) }.and_then(|_| remove_any(src))
        } else {
            Err(e)
        }
    });
    match r {
        Ok(()) => format!("Moved: {} -> {}", disp(src), disp(dst)),
        Err(e) => io_err(&e, "moving", src),
    }
}

fn delete(t: &Path, recursive: bool) -> String {
    let Ok(m) = std::fs::symlink_metadata(t) else { return format!("Error: Path not found: {}", disp(t)) };
    if t.parent().is_none() {
        return format!("Error: refusing to delete a drive root: {}", disp(t));
    }
    if !m.is_dir() || m.file_type().is_symlink() {
        let r = if m.is_dir() { std::fs::remove_dir(t) } else { std::fs::remove_file(t) };
        return match r {
            Ok(()) => format!("Deleted file: {}", disp(t)),
            Err(e) => io_err(&e, "deleting", t),
        };
    }
    let non_empty = std::fs::read_dir(t).map(|mut r| r.next().is_some()).unwrap_or(false);
    if non_empty && !recursive {
        return format!("Error: Directory is not empty: {}. Set recursive=True to delete non-empty directories.", disp(t));
    }
    match if non_empty { std::fs::remove_dir_all(t) } else { std::fs::remove_dir(t) } {
        Ok(()) => format!("Deleted directory: {}", disp(t)),
        Err(e) => io_err(&e, "deleting", t),
    }
}

fn list(p: &Path, pattern: Option<&str>, recursive: bool) -> String {
    if !p.exists() {
        return format!("Error: Directory not found: {}", disp(p));
    }
    if !p.is_dir() {
        return format!("Error: Path is not a directory: {}", disp(p));
    }
    if let Err(e) = std::fs::read_dir(p) {
        return io_err(&e, "listing directory", p);
    }
    let pat = pattern.unwrap_or("*");
    let mut keep = |segs: &[&str], _d: bool| {
        let name = segs.last().copied().unwrap_or("");
        !segs.iter().any(|s| s.starts_with('.')) && fnmatch(pat, name)
    };
    let mut v = walk(p, if recursive { usize::MAX } else { 1 }, &mut keep, 100_000);
    if v.is_empty() {
        let m = pattern.map(|x| format!(" matching \"{x}\"")).unwrap_or_default();
        return format!("Directory {} is empty{m}.", disp(p));
    }
    sort_entries(&mut v, true);
    let mut out = format!("Directory: {}", disp(p));
    if let Some(x) = pattern {
        out.push_str(&format!(" (filter: {x})"));
    }
    for e in v.iter().take(MAX_RESULTS) {
        out.push('\n');
        out.push_str(&entry_line(e));
    }
    if v.len() > MAX_RESULTS {
        out.push_str(&format!("\n... (truncated, {MAX_RESULTS}+ items)"));
    }
    out
}

fn search(root: &Path, pattern: &str, recursive: bool) -> String {
    if !root.is_dir() {
        return format!("Error: Directory not found: {}", disp(root));
    }
    let norm = pattern.replace('/', "\\");
    let mut segs: Vec<&str> = norm.split('\\').filter(|s| !s.is_empty() && *s != ".").collect();
    if recursive {
        segs.insert(0, "**");
    }
    let depth = if segs.contains(&"**") { usize::MAX } else { segs.len() };
    let mut keep = |path: &[&str], _d: bool| glob_match(&segs, path);
    let mut v = walk(root, depth, &mut keep, 100_000);
    if v.is_empty() {
        return format!("No matches found for \"{pattern}\" in {}", disp(root));
    }
    sort_entries(&mut v, false);
    let mut out = format!("Search: \"{pattern}\" in {} ({} matches)", disp(root), v.len());
    for e in v.iter().take(MAX_RESULTS) {
        out.push('\n');
        out.push_str(&entry_line(e));
    }
    if v.len() > MAX_RESULTS {
        out.push_str(&format!("\n... (truncated, {MAX_RESULTS}+ matches)"));
    }
    out
}

fn info(p: &Path) -> String {
    let lm = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return format!("Error: Path not found: {}", disp(p)),
        Err(e) => return io_err(&e, "getting info for", p),
    };
    let is_link = lm.file_type().is_symlink();
    let m = std::fs::metadata(p).unwrap_or(lm.clone());
    let ty = if is_link {
        "Symlink"
    } else if m.is_dir() {
        "Directory"
    } else if m.is_file() {
        "File"
    } else {
        "Other"
    };
    let mut out = format!("Path: {}\nType: {ty}", disp(p));
    if m.is_file() {
        out.push_str(&format!("\nSize: {} ({} bytes)", format_size(m.len()), commas(m.len())));
    }
    let t = |r: std::io::Result<std::time::SystemTime>| r.map(local_time).unwrap_or_else(|_| "unknown".into());
    out.push_str(&format!("\nCreated: {}\nModified: {}\nAccessed: {}", t(m.created()), t(m.modified()), t(m.accessed())));
    out.push_str(&format!("\nRead-only: {}", if m.permissions().readonly() { "True" } else { "False" }));
    if m.is_dir() {
        let (mut f, mut d) = (0usize, 0usize);
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    d += 1;
                } else {
                    f += 1;
                }
            }
        }
        out.push_str(&format!("\nContents: {f} files, {d} directories"));
    } else {
        let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_else(|| "(none)".into());
        out.push_str(&format!("\nExtension: {ext}"));
    }
    if is_link
        && let Ok(t) = std::fs::read_link(p) {
            out.push_str(&format!("\nLink target: {}", t.display()));
        }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching() {
        assert!(fnmatch("*.RS", "lib.rs"));
        assert!(fnmatch("a?c", "abc") && !fnmatch("a?c", "abbc"));
        assert!(fnmatch("[ab]*", "beta") && !fnmatch("[!ab]*", "beta"));
        assert!(fnmatch("[0-9]x", "7x"));
        assert!(fnmatch("*", ""));
        assert!(glob_match(&["**", "*.rs"], &["src", "a", "x.rs"]));
        assert!(glob_match(&["**", "*.rs"], &["x.rs"]));
        assert!(!glob_match(&["*.rs"], &["src", "x.rs"]));
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(commas(10485760), "10,485,760");
        assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
    }

    #[test]
    fn roundtrip() {
        let base = std::env::temp_dir().join(format!("wm-sys-fs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let b = base.display().to_string();
        let r = |mode: &str, path: &str, dst: Option<&str>, c: Option<&str>, pat: Option<&str>, rec: bool, app: bool, ow: bool, off: Option<usize>, lim: Option<usize>| {
            run_in(&base, mode, path, dst, c, pat, rec, app, ow, off, lim)
        };
        assert_eq!(r("write", "d\\a.txt", None, Some("one\ntwo\nthree\n"), None, false, false, false, None, None), format!("Written to {b}\\d\\a.txt (17 bytes)"));
        assert_eq!(r("write", "d\\a.txt", None, Some("four\n"), None, false, true, false, None, None), format!("Appended to {b}\\d\\a.txt (23 bytes)"));
        assert_eq!(r("read", "d/a.txt", None, None, None, false, false, false, None, None), format!("File: {b}\\d\\a.txt\none\ntwo\nthree\nfour\n"));
        assert_eq!(r("read", "d\\a.txt", None, None, None, false, false, false, Some(2), Some(2)), format!("File: {b}\\d\\a.txt\nLines 2-3 of 4:\ntwo\nthree\n"));
        assert_eq!(r("read", "nope.txt", None, None, None, false, false, false, None, None), format!("Error: File not found: {b}\\nope.txt"));
        assert_eq!(r("read", "d", None, None, None, false, false, false, None, None), format!("Error: Path is not a file: {b}\\d"));
        assert_eq!(r("write", "x", None, None, None, false, false, false, None, None), "Error: content parameter is required for write mode.");
        assert_eq!(r("copy", "d\\a.txt", Some("d\\b.txt"), None, None, false, false, false, None, None), format!("Copied file: {b}\\d\\a.txt -> {b}\\d\\b.txt"));
        assert_eq!(r("copy", "d\\a.txt", Some("d\\b.txt"), None, None, false, false, false, None, None), format!("Error: Destination already exists: {b}\\d\\b.txt. Set overwrite=True to replace."));
        assert_eq!(r("copy", "d", Some("e"), None, None, false, false, false, None, None), format!("Copied directory: {b}\\d -> {b}\\e"));
        assert_eq!(r("move", "e\\b.txt", Some("e\\c.log"), None, None, false, false, false, None, None), format!("Moved: {b}\\e\\b.txt -> {b}\\e\\c.log"));
        assert_eq!(r("move", "zz", Some("e\\c.log"), None, None, false, false, false, None, None), format!("Error: Source not found: {b}\\zz"));
        std::fs::write(base.join(".hidden"), "h").unwrap();
        let l = r("list", ".", None, None, None, false, false, false, None, None);
        assert_eq!(l, format!("Directory: {b}\n  [DIR ] d\n  [DIR ] e"));
        let l = r("list", ".", None, None, Some("*.txt"), true, false, false, None, None);
        assert_eq!(l, format!("Directory: {b} (filter: *.txt)\n  [FILE] d\\a.txt  23 B\n  [FILE] d\\b.txt  23 B\n  [FILE] e\\a.txt  23 B"));
        assert_eq!(r("list", "d", None, None, Some("*.md"), false, false, false, None, None), format!("Directory {b}\\d is empty matching \"*.md\"."));
        let s = r("search", ".", None, None, Some("*.log"), true, false, false, None, None);
        assert_eq!(s, format!("Search: \"*.log\" in {b} (1 matches)\n  [FILE] e\\c.log  23 B"));
        assert_eq!(r("search", ".", None, None, Some("*.log"), false, false, false, None, None), format!("No matches found for \"*.log\" in {b}"));
        let i = r("info", "d\\a.txt", None, None, None, false, false, false, None, None);
        assert!(i.starts_with(&format!("Path: {b}\\d\\a.txt\nType: File\nSize: 23 B (23 bytes)\nCreated: 20")), "{i}");
        assert!(i.ends_with("Read-only: False\nExtension: .txt"), "{i}");
        assert!(r("info", "d", None, None, None, false, false, false, None, None).ends_with("Contents: 2 files, 0 directories"));
        assert_eq!(r("delete", "e", None, None, None, false, false, false, None, None), format!("Error: Directory is not empty: {b}\\e. Set recursive=True to delete non-empty directories."));
        assert_eq!(r("delete", "e", None, None, None, true, false, false, None, None), format!("Deleted directory: {b}\\e"));
        assert_eq!(r("delete", "d\\b.txt", None, None, None, false, false, false, None, None), format!("Deleted file: {b}\\d\\b.txt"));
        assert_eq!(r("delete", "e", None, None, None, false, false, false, None, None), format!("Error: Path not found: {b}\\e"));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
