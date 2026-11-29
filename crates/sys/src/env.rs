//! Environment for child shells (spec-tools §1.4 `_prepare_env`): the
//! inherited environment, minus PYTHONHOME, with missing variables filled
//! from the machine and user registry environment, PATH merged and
//! de-duplicated, PATHEXT repaired, identity variables filled, NO_COLOR=1.

use std::collections::BTreeMap;

use windows::Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE};

use crate::registry::{self, Value};

const MACHINE_ENV: &str = "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment";
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC;.CPL;.PY;.PYW";

fn reg_env(root: HKEY, sub: &str) -> Vec<(String, String)> {
    let Ok(key) = registry::open(root, sub, KEY_QUERY_VALUE) else { return vec![] };
    registry::values(&key)
        .into_iter()
        .filter_map(|(n, v)| match &v {
            Value::Str(_) | Value::Expand(_) => registry::as_text(&v).map(|s| (n, s)),
            _ => None,
        })
        .collect()
}

fn path_key(p: &str) -> String {
    p.trim().trim_end_matches('\\').to_lowercase()
}

/// Merge PATH lists in order, dropping empties and case-insensitive duplicates.
pub(crate) fn merge_paths(lists: &[&str]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for l in lists {
        for p in l.split(';') {
            let p = p.trim();
            if !p.is_empty() && seen.insert(path_key(p)) {
                out.push(p);
            }
        }
    }
    out.join(";")
}

/// Case-insensitive env map: UPPER name -> (original name, value).
pub(crate) fn merged_env() -> Vec<(String, String)> {
    let mut m: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        if let (Some(k), Some(v)) = (k.to_str(), v.to_str()) {
            m.insert(k.to_uppercase(), (k.to_string(), v.to_string()));
        }
    }
    m.remove("PYTHONHOME");
    let machine = reg_env(HKEY_LOCAL_MACHINE, MACHINE_ENV);
    let user = reg_env(HKEY_CURRENT_USER, "Environment");
    let find = |l: &[(String, String)], n: &str| l.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.clone());
    for (k, v) in machine.iter().chain(user.iter()) {
        m.entry(k.to_uppercase()).or_insert_with(|| (k.clone(), v.clone()));
    }
    let inherited = m.get("PATH").map(|x| x.1.clone()).unwrap_or_default();
    let path = merge_paths(&[&inherited, &find(&machine, "Path").unwrap_or_default(), &find(&user, "Path").unwrap_or_default()]);
    m.insert("PATH".into(), ("Path".into(), path));
    let pe = m.get("PATHEXT").map(|x| x.1.to_uppercase()).unwrap_or_default();
    if !pe.split(';').any(|e| e.trim() == ".EXE") {
        let v = find(&machine, "PATHEXT").filter(|v| v.to_uppercase().contains(".EXE")).unwrap_or(DEFAULT_PATHEXT.into());
        m.insert("PATHEXT".into(), ("PATHEXT".into(), v));
    }
    let mut fill = |k: &str, v: Option<String>| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            m.entry(k.to_uppercase()).or_insert_with(|| (k.to_string(), v));
        }
    };
    let computer = computer_name();
    fill("COMPUTERNAME", computer.clone());
    fill("USERNAME", user_name());
    let profile = std::env::var("USERPROFILE").ok().or_else(|| {
        let u = user_name()?;
        Some(format!("C:\\Users\\{u}"))
    });
    fill("USERPROFILE", profile.clone());
    if let Some(p) = &profile
        && p.len() >= 2 && p.as_bytes()[1] == b':' {
            fill("HOMEDRIVE", Some(p[..2].to_string()));
            fill("HOMEPATH", Some(p[2..].to_string()));
        }
    fill("USERDOMAIN", computer);
    m.insert("NO_COLOR".into(), ("NO_COLOR".into(), "1".into()));
    m.into_values().collect()
}

fn computer_name() -> Option<String> {
    use windows::Win32::System::WindowsProgramming::GetComputerNameW;
    let mut buf = [0u16; 256];
    let mut n = buf.len() as u32;
    unsafe { GetComputerNameW(Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut n) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..n as usize]))
}

fn user_name() -> Option<String> {
    use windows::Win32::System::WindowsProgramming::GetUserNameW;
    let mut buf = [0u16; 256];
    let mut n = buf.len() as u32;
    unsafe { GetUserNameW(Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut n) }.ok()?;
    Some(wm_core::text::from_wide(&buf[..n as usize]))
}

/// First `exe` found on the merged PATH.
pub(crate) fn which(env: &[(String, String)], exe: &str) -> Option<std::path::PathBuf> {
    let path = env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH"))?.1.clone();
    path.split(';').map(|d| std::path::Path::new(d.trim()).join(exe)).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_merge() {
        assert_eq!(merge_paths(&["C:\\a;c:\\A\\;;C:\\b", "C:\\B;C:\\c"]), "C:\\a;C:\\b;C:\\c");
    }
    #[test]
    fn env_has_basics() {
        let e = merged_env();
        let get = |n: &str| e.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|x| x.1.clone());
        assert_eq!(get("NO_COLOR").as_deref(), Some("1"));
        assert!(get("PATH").unwrap().to_lowercase().contains("system32"));
        assert!(get("PATHEXT").unwrap().to_uppercase().contains(".EXE"));
        assert!(get("PYTHONHOME").is_none());
    }
}
