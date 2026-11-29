//! Text cleanup for anything that goes back to the model.

/// Decode UTF-16 from Win32/UIA. Lone surrogates become U+FFFD (the Python
/// server had to patch this because one emoji in a title broke the JSON).
pub fn from_wide(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

/// Null-terminated UTF-16 for Win32 calls.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn is_private_use(c: char) -> bool {
    matches!(c as u32, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD)
}

/// Strip private-use glyphs (icon fonts in VS Code, Segoe Fluent icons, ...),
/// control characters other than \n and \t, and trim.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if is_private_use(c) {
            continue;
        }
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

/// Clean and collapse to one line (newlines/tabs -> space), then truncate to
/// `max_chars` characters with an ellipsis.
pub fn one_line(s: &str, max_chars: usize) -> String {
    let c = clean(s);
    let mut out = String::with_capacity(c.len().min(max_chars * 4));
    let mut last_space = false;
    let mut n = 0usize;
    for ch in c.chars() {
        let ch = if ch == '\n' || ch == '\t' || ch == '\r' { ' ' } else { ch };
        if ch == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if n >= max_chars {
            out.push('…');
            return out;
        }
        out.push(ch);
        n += 1;
    }
    out
}

/// Escape a string for use inside double quotes in tree output.
pub fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        if c == '"' {
            o.push('\\');
        }
        o.push(c);
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleans() {
        assert_eq!(clean("\u{E700} Save\u{0007} "), "Save");
        assert_eq!(one_line("a\n\n b   c", 10), "a b c");
        assert_eq!(one_line("abcdef", 3), "abc…");
        assert_eq!(from_wide(&[0x48, 0xD800, 0x49, 0]), "H\u{FFFD}I");
    }
}
