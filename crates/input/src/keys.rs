//! Key-name parser and keyboard event builders.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, VIRTUAL_KEY, VkKeyScanW,
};

use crate::INJECT_TAG;

pub const VK_SHIFT: u16 = 0x10;
pub const VK_CONTROL: u16 = 0x11;
pub const VK_MENU: u16 = 0x12;
pub const VK_RETURN: u16 = 0x0D;
pub const VK_TAB: u16 = 0x09;

/// Modifier keys (sorted to the front of a chord).
pub fn is_modifier(vk: u16) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

/// Keys whose scan code carries the E0 prefix (KEYEVENTF_EXTENDEDKEY).
pub fn is_extended(vk: u16) -> bool {
    matches!(
        vk,
        0x03            // cancel (ctrl+break)
        | 0x21..=0x28   // pgup pgdn end home left up right down
        | 0x2C          // print screen
        | 0x2D | 0x2E   // insert delete
        | 0x5B..=0x5D   // lwin rwin apps
        | 0x5F          // sleep
        | 0x6F          // numpad divide
        | 0x90          // numlock
        | 0xA3 | 0xA5   // right ctrl, right alt
        | 0xA6..=0xB7 // browser / volume / media / launch keys
    )
}

fn named(name: &str) -> Option<u16> {
    let vk = match name {
        "ctrl" | "control" | "ctl" => 0x11,
        "lctrl" | "lcontrol" | "leftctrl" | "leftcontrol" => 0xA2,
        "rctrl" | "rcontrol" | "rightctrl" | "rightcontrol" => 0xA3,
        "alt" | "option" | "opt" | "menu" => 0x12,
        "lalt" | "lmenu" | "leftalt" => 0xA4,
        "ralt" | "rmenu" | "rightalt" | "altgr" => 0xA5,
        "shift" => 0x10,
        "lshift" | "leftshift" => 0xA0,
        "rshift" | "rightshift" => 0xA1,
        "win" | "windows" | "cmd" | "command" | "super" | "meta" | "lwin" | "leftwin" | "start" => 0x5B,
        "rwin" | "rightwin" => 0x5C,
        "esc" | "escape" => 0x1B,
        "enter" | "return" | "ret" => 0x0D,
        "backspace" | "back" | "bksp" | "bs" => 0x08,
        "del" | "delete" => 0x2E,
        "ins" | "insert" => 0x2D,
        "pgup" | "pageup" | "prior" => 0x21,
        "pgdn" | "pagedown" | "pgdown" | "next" => 0x22,
        "home" => 0x24,
        "end" => 0x23,
        "up" | "arrowup" | "uparrow" => 0x26,
        "down" | "arrowdown" | "downarrow" => 0x28,
        "left" | "arrowleft" | "leftarrow" => 0x25,
        "right" | "arrowright" | "rightarrow" => 0x27,
        "tab" => 0x09,
        "space" | "spacebar" => 0x20,
        "capslock" | "caps" | "capital" => 0x14,
        "numlock" => 0x90,
        "scrolllock" | "scroll" => 0x91,
        "printscreen" | "prtsc" | "prtscn" | "prtscr" | "print" | "snapshot" => 0x2C,
        "pause" | "break" => 0x13,
        "apps" | "contextmenu" | "application" => 0x5D,
        "clear" => 0x0C,
        "sleep" => 0x5F,
        "multiply" | "numpadmultiply" => 0x6A,
        "add" | "numpadadd" => 0x6B,
        "separator" => 0x6C,
        "subtract" | "numpadsubtract" => 0x6D,
        "decimal" | "numpaddecimal" => 0x6E,
        "divide" | "numpaddivide" => 0x6F,
        "volumemute" | "mute" => 0xAD,
        "volumedown" => 0xAE,
        "volumeup" => 0xAF,
        "medianext" | "mediannexttrack" | "nexttrack" => 0xB0,
        "mediaprev" | "mediaprevious" | "mediaprevtrack" | "prevtrack" => 0xB1,
        "mediastop" => 0xB2,
        "mediaplaypause" | "playpause" | "mediaplay" => 0xB3,
        "browserback" => 0xA6,
        "browserforward" => 0xA7,
        "browserrefresh" => 0xA8,
        "browserstop" => 0xA9,
        "browsersearch" => 0xAA,
        "browserfavorites" => 0xAB,
        "browserhome" => 0xAC,
        "launchmail" => 0xB4,
        "plus" | "equal" | "equals" => 0xBB,
        "minus" | "hyphen" | "dash" => 0xBD,
        "comma" => 0xBC,
        "period" | "dot" => 0xBE,
        "semicolon" => 0xBA,
        "slash" => 0xBF,
        "backslash" => 0xDC,
        "backtick" | "grave" | "tilde" => 0xC0,
        "lbracket" | "openbracket" => 0xDB,
        "rbracket" | "closebracket" => 0xDD,
        "quote" | "apostrophe" => 0xDE,
        _ => {
            if let Some(n) = name.strip_prefix("numpad").or_else(|| name.strip_prefix("num")) {
                if n.len() == 1 && n.as_bytes()[0].is_ascii_digit() {
                    return Some(0x60 + (n.as_bytes()[0] - b'0') as u16);
                }
            }
            if let Some(n) = name.strip_prefix('f') {
                if let Ok(k) = n.parse::<u16>() {
                    if (1..=24).contains(&k) {
                        return Some(0x70 + k - 1);
                    }
                }
            }
            return None;
        }
    };
    Some(vk)
}

/// One token -> (vk, implied modifiers from the keyboard layout).
fn token_vk(tok: &str) -> Option<(u16, Vec<u16>)> {
    let mut chars = tok.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphabetic() {
            return Some((c.to_ascii_uppercase() as u16, vec![]));
        }
        if c.is_ascii_digit() {
            return Some((c as u16, vec![]));
        }
        if c == ' ' {
            return Some((0x20, vec![]));
        }
        let mut buf = [0u16; 2];
        if c.encode_utf16(&mut buf).len() != 1 {
            return None;
        }
        let r = unsafe { VkKeyScanW(buf[0]) };
        if r == -1 {
            return None;
        }
        let vk = (r as u16) & 0xFF;
        let st = ((r as u16) >> 8) & 0xFF;
        let mut mods = vec![];
        if st & 1 != 0 {
            mods.push(VK_SHIFT);
        }
        if st & 2 != 0 {
            mods.push(VK_CONTROL);
        }
        if st & 4 != 0 {
            mods.push(VK_MENU);
        }
        return Some((vk, mods));
    }
    let norm: String = tok.chars().filter(|c| !matches!(c, '_' | '-' | ' ')).flat_map(|c| c.to_lowercase()).collect();
    named(&norm).map(|vk| (vk, vec![]))
}

fn split_chord(chord: &str) -> Vec<String> {
    // "ctrl++" / "+" mean the plus character; otherwise split on '+'.
    let s = chord.trim();
    if s == "+" {
        return vec!["+".into()];
    }
    let mut toks: Vec<String> = Vec::new();
    let (body, trailing_plus) = match s.strip_suffix("++") {
        Some(b) => (b, true),
        None => (s, false),
    };
    for t in body.split('+') {
        toks.push(t.trim().to_string());
    }
    if trailing_plus {
        toks.push("+".into());
    }
    toks
}

pub fn parse(chord: &str) -> anyhow::Result<Vec<u16>> {
    let toks = split_chord(chord);
    if toks.iter().all(|t| t.is_empty()) {
        anyhow::bail!("Empty key combination {chord:?}");
    }
    let mut mods: Vec<u16> = Vec::new();
    let mut keys: Vec<u16> = Vec::new();
    for t in &toks {
        if t.is_empty() {
            anyhow::bail!("Empty key name in {chord:?} (use \"plus\" for the + key)");
        }
        let Some((vk, implied)) = token_vk(t) else {
            anyhow::bail!(
                "Unknown key {t:?} in {chord:?}. Use names like ctrl, alt, shift, win, enter, esc, tab, space, \
                 backspace, delete, home, end, pgup, pgdn, up, down, left, right, f1-f24, or a single character"
            );
        };
        for m in implied {
            if !mods.contains(&m) {
                mods.push(m);
            }
        }
        let list = if is_modifier(vk) { &mut mods } else { &mut keys };
        if !list.contains(&vk) {
            list.push(vk);
        }
    }
    mods.extend(keys);
    Ok(mods)
}

pub fn key_event(vk: u16, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended(vk) || (scan >> 8) & 0xFF == 0xE0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: (scan & 0xFF) as u16, dwFlags: flags, time: 0, dwExtraInfo: INJECT_TAG },
        },
    }
}

fn unicode_event(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0), wScan: unit, dwFlags: flags, time: 0, dwExtraInfo: INJECT_TAG },
        },
    }
}

/// Down in order, up in reverse.
pub fn chord_events(vks: &[u16], out: &mut Vec<INPUT>) {
    for &vk in vks {
        out.push(key_event(vk, false));
    }
    for &vk in vks.iter().rev() {
        out.push(key_event(vk, true));
    }
}

/// Events for one character: '\n' Enter, '\t' Tab, '\r' nothing, else
/// KEYEVENTF_UNICODE down/up per UTF-16 unit (surrogate pairs -> two pairs).
pub fn char_events(c: char, out: &mut Vec<INPUT>) {
    match c {
        '\r' => {}
        '\n' => chord_events(&[VK_RETURN], out),
        '\t' => chord_events(&[VK_TAB], out),
        _ => {
            let mut buf = [0u16; 2];
            for &u in c.encode_utf16(&mut buf).iter() {
                out.push(unicode_event(u, false));
                out.push(unicode_event(u, true));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses() {
        assert_eq!(parse("ctrl+a").unwrap(), vec![0x11, 0x41]);
        assert_eq!(parse("Ctrl+Shift+Esc").unwrap(), vec![0x11, 0x10, 0x1B]);
        assert_eq!(parse("a+ctrl").unwrap(), vec![0x11, 0x41]);
        assert_eq!(parse("win+r").unwrap(), vec![0x5B, 0x52]);
        assert_eq!(parse("alt+F4").unwrap(), vec![0x12, 0x73]);
        assert_eq!(parse("f24").unwrap(), vec![0x87]);
        assert_eq!(parse("Page Up").unwrap(), vec![0x21]);
        assert_eq!(parse("page_down").unwrap(), vec![0x22]);
        assert_eq!(parse("command+option+esc").unwrap(), vec![0x5B, 0x12, 0x1B]);
        assert_eq!(parse("ctrl+plus").unwrap(), vec![0x11, 0xBB]);
        assert_eq!(parse("numpad7").unwrap(), vec![0x67]);
        assert_eq!(parse("ctrl + 1").unwrap(), vec![0x11, 0x31]);
        assert_eq!(parse("RETURN").unwrap(), vec![0x0D]);
        assert!(parse("ctrl+foo").unwrap_err().to_string().contains("\"foo\""));
        assert!(parse("").is_err());
        assert!(parse("f25").is_err());
    }
    #[test]
    fn plus_char() {
        let v = parse("ctrl++").unwrap();
        assert_eq!(v[0], 0x11);
        assert_eq!(*v.last().unwrap(), 0xBB); // '+' is shift+OEM_PLUS on US layouts
    }
    #[test]
    fn extended_flags() {
        for vk in [0x25u16, 0x26, 0x27, 0x28, 0x24, 0x23, 0x21, 0x22, 0x2D, 0x2E, 0xA3, 0xA5, 0x6F, 0x5B] {
            let e = key_event(vk, false);
            assert!(unsafe { e.Anonymous.ki.dwFlags }.contains(KEYEVENTF_EXTENDEDKEY), "vk {vk:#x}");
        }
        for vk in [0x41u16, 0x0D, 0x11, 0x12, 0x10, 0x1B, 0x70] {
            let e = key_event(vk, false);
            assert!(!unsafe { e.Anonymous.ki.dwFlags }.contains(KEYEVENTF_EXTENDEDKEY), "vk {vk:#x}");
        }
    }
    #[test]
    fn chars() {
        let mut v = vec![];
        char_events('a', &mut v);
        assert_eq!(v.len(), 2);
        v.clear();
        char_events('😀', &mut v);
        assert_eq!(v.len(), 4);
        assert_eq!(unsafe { v[0].Anonymous.ki.wScan }, 0xD83D);
        assert_eq!(unsafe { v[2].Anonymous.ki.wScan }, 0xDE00);
        v.clear();
        char_events('\r', &mut v);
        assert!(v.is_empty());
        char_events('\n', &mut v);
        assert_eq!(unsafe { v[0].Anonymous.ki.wVk }.0, 0x0D);
    }
}
