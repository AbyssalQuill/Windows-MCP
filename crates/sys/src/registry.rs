//! Registry tool on the native Reg* APIs (no PowerShell). Paths use the
//! PowerShell forms ("HKCU:\Software\X", "Registry::HKEY_CURRENT_USER\..."),
//! output mimics the old PowerShell-backed tool (spec-tools §1.21).

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Registry::*;
use windows::core::{PCWSTR, PWSTR};
use wm_core::text::wide;

pub(crate) struct Key(pub HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Str(String),
    Expand(String),
    Binary(Vec<u8>),
    DWord(u32),
    QWord(u64),
    Multi(Vec<String>),
    None,
    Other(u32, Vec<u8>),
}

/// Parse a registry path into (root, hive display name, sub key).
pub(crate) fn parse_path(path: &str) -> Result<(HKEY, &'static str, String), String> {
    let mut p = path.trim().replace('/', "\\");
    for pre in ["microsoft.powershell.core\\registry::", "registry::"] {
        if p.to_ascii_lowercase().starts_with(pre) {
            p = p[pre.len()..].to_string();
        }
    }
    let (head, rest) = match p.find(['\\', ':']) {
        Some(i) => (&p[..i], &p[i..]),
        None => (&p[..], ""),
    };
    let (root, name) = match head.to_ascii_uppercase().as_str() {
        "HKCU" | "HKEY_CURRENT_USER" => (HKEY_CURRENT_USER, "HKEY_CURRENT_USER"),
        "HKLM" | "HKEY_LOCAL_MACHINE" => (HKEY_LOCAL_MACHINE, "HKEY_LOCAL_MACHINE"),
        "HKCR" | "HKEY_CLASSES_ROOT" => (HKEY_CLASSES_ROOT, "HKEY_CLASSES_ROOT"),
        "HKU" | "HKEY_USERS" => (HKEY_USERS, "HKEY_USERS"),
        "HKCC" | "HKEY_CURRENT_CONFIG" => (HKEY_CURRENT_CONFIG, "HKEY_CURRENT_CONFIG"),
        _ => return Err(format!("Cannot find drive. A drive with the name '{head}' does not exist.")),
    };
    let rest = rest.trim_start_matches(':');
    let sub = rest.split('\\').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\\");
    Ok((root, name, sub))
}

pub(crate) fn open(root: HKEY, sub: &str, sam: REG_SAM_FLAGS) -> Result<Key, WIN32_ERROR> {
    let w = wide(sub);
    let mut hk = HKEY::default();
    let e = unsafe { RegOpenKeyExW(root, PCWSTR(w.as_ptr()), None, sam, &mut hk) };
    if e == ERROR_SUCCESS { Ok(Key(hk)) } else { Err(e) }
}

fn create(root: HKEY, sub: &str) -> Result<Key, WIN32_ERROR> {
    let w = wide(sub);
    let mut hk = HKEY::default();
    let e = unsafe {
        RegCreateKeyExW(root, PCWSTR(w.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE | KEY_QUERY_VALUE, None, &mut hk, None)
    };
    if e == ERROR_SUCCESS { Ok(Key(hk)) } else { Err(e) }
}

fn u16s(b: &[u8]) -> Vec<u16> {
    b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect()
}

fn decode(ty: u32, data: Vec<u8>) -> Value {
    let s = |d: &[u8]| wm_core::text::from_wide(&u16s(d));
    match REG_VALUE_TYPE(ty) {
        REG_SZ => Value::Str(s(&data)),
        REG_EXPAND_SZ => Value::Expand(s(&data)),
        REG_BINARY => Value::Binary(data),
        REG_DWORD if data.len() >= 4 => Value::DWord(u32::from_le_bytes(data[..4].try_into().unwrap())),
        REG_QWORD if data.len() >= 8 => Value::QWord(u64::from_le_bytes(data[..8].try_into().unwrap())),
        REG_MULTI_SZ => {
            let w = u16s(&data);
            let mut v: Vec<String> = w.split(|&c| c == 0).map(String::from_utf16_lossy).collect();
            while v.last().is_some_and(|s| s.is_empty()) {
                v.pop();
            }
            Value::Multi(v)
        }
        REG_NONE => Value::None,
        _ => Value::Other(ty, data),
    }
}

pub(crate) fn read_value(key: &Key, name: &str) -> Result<Value, WIN32_ERROR> {
    let w = wide(name);
    let mut buf = vec![0u8; 512];
    loop {
        let mut ty = REG_VALUE_TYPE(0);
        let mut len = buf.len() as u32;
        let e = unsafe { RegQueryValueExW(key.0, PCWSTR(w.as_ptr()), None, Some(&mut ty), Some(buf.as_mut_ptr()), Some(&mut len)) };
        if e == ERROR_MORE_DATA {
            buf.resize(len as usize + 2, 0);
            continue;
        }
        if e != ERROR_SUCCESS {
            return Err(e);
        }
        buf.truncate(len as usize);
        return Ok(decode(ty.0, buf));
    }
}

/// All values of a key in registry order: (name, value).
pub(crate) fn values(key: &Key) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut name = vec![0u16; 16384];
    let mut data = vec![0u8; 4096];
    let mut i = 0u32;
    loop {
        let mut nlen = name.len() as u32;
        let mut dlen = data.len() as u32;
        let mut ty = 0u32;
        let e = unsafe {
            RegEnumValueW(key.0, i, Some(PWSTR(name.as_mut_ptr())), &mut nlen, None, Some(&mut ty), Some(data.as_mut_ptr()), Some(&mut dlen))
        };
        if e == ERROR_MORE_DATA {
            data.resize(dlen as usize + 2, 0);
            continue;
        }
        if e != ERROR_SUCCESS {
            break;
        }
        out.push((String::from_utf16_lossy(&name[..nlen as usize]), decode(ty, data[..dlen as usize].to_vec())));
        i += 1;
    }
    out
}

pub(crate) fn subkeys(key: &Key) -> Vec<String> {
    let mut out = Vec::new();
    let mut name = vec![0u16; 512];
    let mut i = 0u32;
    loop {
        let mut nlen = name.len() as u32;
        let e = unsafe { RegEnumKeyExW(key.0, i, Some(PWSTR(name.as_mut_ptr())), &mut nlen, None, None, None, None) };
        if e != ERROR_SUCCESS {
            break;
        }
        out.push(String::from_utf16_lossy(&name[..nlen as usize]));
        i += 1;
    }
    out
}

pub(crate) fn expand(s: &str) -> String {
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    let w = wide(s);
    let mut buf = vec![0u16; 1024];
    loop {
        let n = unsafe { ExpandEnvironmentStringsW(PCWSTR(w.as_ptr()), Some(&mut buf)) } as usize;
        if n == 0 {
            return s.to_string();
        }
        if n > buf.len() {
            buf.resize(n, 0);
            continue;
        }
        return wm_core::text::from_wide(&buf[..n]);
    }
}

/// String value as Get-ItemProperty shows it (REG_EXPAND_SZ expanded).
pub(crate) fn as_text(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.clone()),
        Value::Expand(s) => Some(expand(s)),
        _ => None,
    }
}

const TYPES: [&str; 6] = ["String", "ExpandString", "Binary", "DWord", "MultiString", "QWord"];

fn canonical_type(kind: &str) -> Option<&'static str> {
    let k = kind.trim();
    let k = if k.is_empty() { "String" } else { k };
    TYPES.iter().copied().find(|t| t.eq_ignore_ascii_case(k))
}

fn parse_int(s: &str) -> Option<i128> {
    let t = s.trim().replace('_', "");
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r.to_string()),
        None => (false, t.trim_start_matches('+').to_string()),
    };
    let v = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i128::from_str_radix(h, 16).ok()?
    } else {
        t.parse::<i128>().ok()?
    };
    Some(if neg { -v } else { v })
}

/// Encode `value` for `kind` (canonical type name) as (REG type, bytes).
pub(crate) fn encode(kind: &str, value: &str) -> Result<(REG_VALUE_TYPE, Vec<u8>), String> {
    let wbytes = |s: &str| -> Vec<u8> { s.encode_utf16().chain([0]).flat_map(|c| c.to_le_bytes()).collect() };
    match kind {
        "String" => Ok((REG_SZ, wbytes(value))),
        "ExpandString" => Ok((REG_EXPAND_SZ, wbytes(value))),
        "DWord" => {
            let v = parse_int(value).filter(|v| (i32::MIN as i128..=u32::MAX as i128).contains(v)).ok_or_else(|| {
                format!("Cannot convert value \"{value}\" to type DWord (expected a 32-bit integer, decimal or 0x hex).")
            })?;
            Ok((REG_DWORD, (v as i64 as u32).to_le_bytes().to_vec()))
        }
        "QWord" => {
            let v = parse_int(value).filter(|v| (i64::MIN as i128..=u64::MAX as i128).contains(v)).ok_or_else(|| {
                format!("Cannot convert value \"{value}\" to type QWord (expected a 64-bit integer, decimal or 0x hex).")
            })?;
            Ok((REG_QWORD, (v as u64).to_le_bytes().to_vec()))
        }
        "Binary" => {
            let mut out = Vec::new();
            for tok in value.split([',', ' ', ';']).filter(|t| !t.trim().is_empty()) {
                let b = parse_int(tok).filter(|v| (0..=255).contains(v)).ok_or_else(|| {
                    format!("Cannot convert value \"{value}\" to type Binary (expected bytes like \"1,2,0xFF\").")
                })?;
                out.push(b as u8);
            }
            Ok((REG_BINARY, out))
        }
        "MultiString" => {
            let mut w: Vec<u16> = Vec::new();
            for line in value.split('\n') {
                w.extend(line.trim_end_matches('\r').encode_utf16());
                w.push(0);
            }
            w.push(0);
            Ok((REG_MULTI_SZ, w.into_iter().flat_map(|c| c.to_le_bytes()).collect()))
        }
        _ => unreachable!(),
    }
}

/// `Select-Object -ExpandProperty` style (one element per line, DWORD signed).
fn fmt_expand(v: &Value) -> String {
    match v {
        Value::Str(_) | Value::Expand(_) => as_text(v).unwrap_or_default(),
        Value::DWord(d) => (*d as i32).to_string(),
        Value::QWord(q) => (*q as i64).to_string(),
        Value::Binary(b) | Value::Other(_, b) => b.iter().map(|x| x.to_string()).collect::<Vec<_>>().join("\n"),
        Value::Multi(m) => m.join("\n"),
        Value::None => String::new(),
    }
}

/// Format-List style (collections as {a, b, c, d...} with the default enumeration limit 4).
fn fmt_list(v: &Value) -> String {
    fn coll<T: ToString>(items: &[T]) -> String {
        let mut s: Vec<String> = items.iter().take(4).map(|x| x.to_string()).collect();
        if items.len() > 4 {
            let last = s.pop().unwrap_or_default();
            s.push(format!("{last}..."));
        }
        format!("{{{}}}", s.join(", "))
    }
    match v {
        Value::Binary(b) | Value::Other(_, b) => coll(b),
        Value::Multi(m) => coll(m),
        o => fmt_expand(o),
    }
}

fn err_text(e: WIN32_ERROR) -> String {
    windows::core::Error::from(e.to_hresult()).message().trim().to_string()
}

/// mode get|set|delete|list; returns the text result ("Error ..." texts for
/// registry failures, like the old tool). Err only for impossible states.
pub fn run(mode: &str, path: &str, name: Option<&str>, value: Option<&str>, kind: &str) -> anyhow::Result<String> {
    let name = name.map(str::trim_end);
    let mode = mode.trim().to_ascii_lowercase();
    let not_found = |verb: &str| format!("Error {verb} registry: Cannot find path '{path}' because it does not exist.");
    let (root, hive, sub) = match parse_path(path) {
        Ok(x) => x,
        Err(e) => {
            let verb = if mode == "set" { "writing" } else { "reading" };
            return Ok(format!("Error {verb} registry: {e}"));
        }
    };
    let full = if sub.is_empty() { hive.to_string() } else { format!("{hive}\\{sub}") };
    Ok(match mode.as_str() {
        "get" => {
            let Some(n) = name else { return Ok("Error: name parameter is required for get mode.".into()) };
            let key = match open(root, &sub, KEY_QUERY_VALUE) {
                Ok(k) => k,
                Err(_) => return Ok(not_found("reading")),
            };
            let lookup = if n == "(default)" { "" } else { n };
            match read_value(&key, lookup) {
                Ok(v) => format!("Registry value [{path}] \"{n}\" = {}", fmt_expand(&v).trim()),
                Err(e) if e == ERROR_FILE_NOT_FOUND => {
                    format!("Error reading registry: Property {n} does not exist at path {full}.")
                }
                Err(e) => format!("Error reading registry: {}", err_text(e)),
            }
        }
        "set" => {
            let Some(n) = name else { return Ok("Error: name parameter is required for set mode.".into()) };
            let Some(v) = value else { return Ok("Error: value parameter is required for set mode.".into()) };
            let Some(t) = canonical_type(kind) else {
                return Ok(format!(
                    "Error: invalid registry type '{kind}'. Allowed: Binary, DWord, ExpandString, MultiString, QWord, String"
                ));
            };
            let (ty, bytes) = match encode(t, v) {
                Ok(x) => x,
                Err(e) => return Ok(format!("Error writing registry: {e}")),
            };
            let key = match create(root, &sub) {
                Ok(k) => k,
                Err(e) => return Ok(format!("Error writing registry: {}", err_text(e))),
            };
            let wn = wide(if n == "(default)" { "" } else { n });
            let e = unsafe { RegSetValueExW(key.0, PCWSTR(wn.as_ptr()), None, ty, Some(&bytes)) };
            if e != ERROR_SUCCESS {
                return Ok(format!("Error writing registry: {}", err_text(e)));
            }
            format!("Registry value [{path}] \"{n}\" set to \"{v}\" (type: {t}).")
        }
        "delete" => match name {
            Some(n) => {
                let key = match open(root, &sub, KEY_SET_VALUE) {
                    Ok(k) => k,
                    Err(_) => return Ok(not_found("deleting")),
                };
                let wn = wide(if n == "(default)" { "" } else { n });
                let e = unsafe { RegDeleteValueW(key.0, PCWSTR(wn.as_ptr())) };
                if e == ERROR_FILE_NOT_FOUND {
                    format!("Error deleting registry: Property {n} does not exist at path {full}.")
                } else if e != ERROR_SUCCESS {
                    format!("Error deleting registry: {}", err_text(e))
                } else {
                    format!("Registry value [{path}] \"{n}\" deleted.")
                }
            }
            None => {
                // Guard: never delete a hive or a top-level key (HKCU:\Software ...).
                if sub.split('\\').count() < 2 {
                    return Ok(format!(
                        "Error deleting registry: refusing to delete top-level key [{path}]; delete a deeper key or individual values."
                    ));
                }
                if open(root, &sub, KEY_READ).is_err() {
                    return Ok(not_found("deleting"));
                }
                let ws = wide(&sub);
                let e = unsafe { RegDeleteTreeW(root, PCWSTR(ws.as_ptr())) };
                if e != ERROR_SUCCESS && e != ERROR_FILE_NOT_FOUND {
                    return Ok(format!("Error deleting registry: {}", err_text(e)));
                }
                // RegDeleteTree removes the key itself on current Windows; make sure.
                let _ = unsafe { RegDeleteKeyW(root, PCWSTR(ws.as_ptr())) };
                format!("Registry key [{path}] deleted.")
            }
        },
        "list" => {
            let key = match open(root, &sub, KEY_READ) {
                Ok(k) => k,
                Err(_) => return Ok(not_found("reading")),
            };
            let vals = values(&key);
            let subs = subkeys(&key);
            let mut out = format!("Registry key [{path}]:");
            if vals.is_empty() && subs.is_empty() {
                out.push_str("\nNo values or sub-keys found.");
                return Ok(out);
            }
            if !vals.is_empty() {
                let names: Vec<String> =
                    vals.iter().map(|(n, _)| if n.is_empty() { "(default)".to_string() } else { n.clone() }).collect();
                let w = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
                out.push_str("\nValues:");
                for (n, (_, v)) in names.iter().zip(&vals) {
                    let pad = w - n.chars().count();
                    out.push_str(&format!("\n{n}{} : {}", " ".repeat(pad), fmt_list(v)));
                }
            }
            if !subs.is_empty() {
                if !vals.is_empty() {
                    out.push('\n');
                }
                out.push_str("\nSub-Keys:");
                for s in &subs {
                    out.push('\n');
                    out.push_str(s);
                }
            }
            out
        }
        o => format!("Error: invalid mode '{o}'. Use get, set, delete or list."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let (r, h, s) = parse_path("HKCU:\\Software\\X\\").unwrap();
        assert!(r == HKEY_CURRENT_USER && h == "HKEY_CURRENT_USER" && s == "Software\\X");
        assert_eq!(parse_path("Registry::HKEY_LOCAL_MACHINE\\SOFTWARE").unwrap().2, "SOFTWARE");
        assert_eq!(parse_path("Microsoft.PowerShell.Core\\Registry::HKCU\\a/b").unwrap().2, "a\\b");
        assert_eq!(parse_path("HKEY_USERS").unwrap().1, "HKEY_USERS");
        assert_eq!(parse_path("hkcc:").unwrap().2, "");
        assert!(parse_path("HKXX:\\a").is_err());
    }

    #[test]
    fn encoding() {
        assert_eq!(encode("DWord", "0x10").unwrap().1, vec![16, 0, 0, 0]);
        assert_eq!(encode("DWord", "-1").unwrap().1, vec![255; 4]);
        assert!(encode("DWord", "4294967296").is_err());
        assert_eq!(encode("Binary", "1, 2,0xFF").unwrap().1, vec![1, 2, 255]);
        assert!(encode("Binary", "256").is_err());
        assert_eq!(decode(REG_MULTI_SZ.0, encode("MultiString", "a\nb").unwrap().1), Value::Multi(vec!["a".into(), "b".into()]));
        assert_eq!(canonical_type("dword"), Some("DWord"));
        assert_eq!(fmt_list(&Value::Binary(vec![1, 2, 3, 4, 5])), "{1, 2, 3, 4...}");
        assert_eq!(fmt_expand(&Value::DWord(u32::MAX)), "-1");
    }

    /// Live round trip under HKCU\Software\winmcp-test (deleted afterwards).
    #[test]
    fn live_roundtrip() {
        let base = format!("HKCU:\\Software\\winmcp-test\\t{}", std::process::id());
        let r = |m: &str, p: &str, n: Option<&str>, v: Option<&str>, k: &str| run(m, p, n, v, k).unwrap();
        assert_eq!(r("set", &base, Some("s"), Some("hello 世界"), "String"), format!("Registry value [{base}] \"s\" set to \"hello 世界\" (type: String)."));
        assert_eq!(r("get", &base, Some("s"), None, ""), format!("Registry value [{base}] \"s\" = hello 世界"));
        r("set", &base, Some("d"), Some("42"), "dword");
        r("set", &base, Some("q"), Some("0x1_0000_0000"), "QWord");
        r("set", &base, Some("b"), Some("1,2,3,4,5"), "Binary");
        r("set", &base, Some("m"), Some("x\ny"), "MultiString");
        r("set", &base, Some("e"), Some("%SystemRoot%\\x"), "ExpandString");
        r("set", &format!("{base}\\child"), Some("z"), Some("1"), "String");
        assert_eq!(r("get", &base, Some("d"), None, ""), format!("Registry value [{base}] \"d\" = 42"));
        assert_eq!(r("get", &base, Some("q"), None, ""), format!("Registry value [{base}] \"q\" = 4294967296"));
        assert_eq!(r("get", &base, Some("m"), None, ""), format!("Registry value [{base}] \"m\" = x\ny"));
        assert!(r("get", &base, Some("e"), None, "").to_lowercase().contains("windows\\x"));
        let l = r("list", &base, None, None, "");
        assert!(l.starts_with(&format!("Registry key [{base}]:\nValues:\ns : hello 世界\nd : 42")), "{l}");
        assert!(l.contains("\nb : {1, 2, 3, 4...}") && l.contains("\nm : {x, y}") && l.ends_with("\n\nSub-Keys:\nchild"), "{l}");
        assert_eq!(r("get", &base, Some("nope"), None, ""), format!("Error reading registry: Property nope does not exist at path HKEY_CURRENT_USER\\{}.", &base[6..]));
        assert_eq!(r("set", &base, Some("x"), Some("1"), "Bogus"), "Error: invalid registry type 'Bogus'. Allowed: Binary, DWord, ExpandString, MultiString, QWord, String");
        assert_eq!(r("delete", &base, Some("s"), None, ""), format!("Registry value [{base}] \"s\" deleted."));
        assert!(r("get", &base, Some("s"), None, "").starts_with("Error reading registry: Property s"));
        assert!(r("delete", "HKCU:\\Software", None, None, "").contains("refusing"));
        assert_eq!(r("delete", &base, None, None, ""), format!("Registry key [{base}] deleted."));
        assert!(r("list", &base, None, None, "").contains("because it does not exist"));
        // Remove the (now empty) parent test key.
        let ws = wide("Software\\winmcp-test");
        unsafe {
            let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(ws.as_ptr()));
        }
    }
}
