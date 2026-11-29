//! Text formatting shared by Screenshot / Snapshot / Control.

use wm_core::text::one_line;
use wm_core::{Monitor, Point, Rect, WindowInfo};

/// Simple aligned table (like tabulate "simple"): header, dashes, rows.
/// Columns whose `right[i]` is true are right-aligned.
pub fn table(headers: &[&str], rows: &[Vec<String>], right: &[bool]) -> String {
    let n = headers.len();
    let mut w: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let pad = |s: &str, i: usize| {
        let len = s.chars().count();
        let fill = " ".repeat(w[i].saturating_sub(len));
        if right.get(i).copied().unwrap_or(false) { format!("{fill}{s}") } else { format!("{s}{fill}") }
    };
    let mut out = String::new();
    out.push_str(headers.iter().enumerate().map(|(i, h)| pad(h, i)).collect::<Vec<_>>().join("  ").trim_end());
    out.push('\n');
    out.push_str(&w.iter().map(|x| "-".repeat(*x)).collect::<Vec<_>>().join("  "));
    for r in rows {
        out.push('\n');
        out.push_str(r.iter().enumerate().map(|(i, c)| pad(c, i)).collect::<Vec<_>>().join("  ").trim_end());
    }
    out
}

fn window_row(w: &WindowInfo) -> Vec<String> {
    let title = if w.title.is_empty() { format!("({})", w.class) } else { one_line(&w.title, 60) };
    vec![
        title,
        w.process.clone(),
        w.z.to_string(),
        w.state.as_str().to_string(),
        format!("{}x{}", w.frame.width(), w.frame.height()),
        format!("{},{}", w.frame.left, w.frame.top),
        w.hwnd.to_string(),
    ]
}

const WIN_HEADERS: &[&str] = &["Name", "Process", "Z", "Status", "Size", "Pos", "Handle"];
const WIN_RIGHT: &[bool] = &[false, false, true, false, true, true, true];

pub fn windows_section(focused: Option<&WindowInfo>, others: &[WindowInfo]) -> String {
    let mut s = String::from("Focused Window:\n");
    match focused {
        Some(f) => s.push_str(&table(WIN_HEADERS, &[window_row(f)], WIN_RIGHT)),
        None => s.push_str("No active window found"),
    }
    s.push_str("\n\nOpened Windows:\n");
    if others.is_empty() {
        s.push_str("No windows found");
    } else {
        let rows: Vec<Vec<String>> = others.iter().map(window_row).collect();
        s.push_str(&table(WIN_HEADERS, &rows, WIN_RIGHT));
    }
    s
}

pub fn displays_line(mons: &[Monitor]) -> String {
    let parts: Vec<String> = mons
        .iter()
        .map(|m| {
            format!(
                "{}:{} {}{}{}",
                m.index,
                m.device,
                m.rect,
                if m.primary { " primary" } else { "" },
                if (m.scale - 1.0).abs() > 1e-6 { format!(" scale {}", m.scale) } else { String::new() }
            )
        })
        .collect();
    format!("Visible Displays: {}", parts.join("; "))
}

pub fn cursor_line(p: Option<Point>) -> String {
    match p {
        Some(p) => format!("Cursor Position: ({}, {})", p.x, p.y),
        None => "Cursor Position: None".into(),
    }
}

/// Lines describing how image pixels map to screen pixels.
/// `origin` = screen coordinate of image pixel (0,0); `k` = screen px per image px.
pub fn mapping_lines(orig_w: u32, orig_h: u32, img_w: u32, img_h: u32, origin: Point, k: f64) -> Vec<String> {
    let mut v = Vec::new();
    if (k - 1.0).abs() < 1e-9 {
        v.push(format!("Screenshot Size: ({img_w},{img_h})"));
    } else {
        let k = (k * 1e6).round() / 1e6;
        v.push(format!("Screenshot Original Size: ({orig_w},{orig_h})"));
        v.push(format!(
            "Screenshot Coordinate Scale: {k} — image pixels are downscaled; multiply every image pixel coordinate by {k} before passing to Click, Move, Scroll, or any loc= argument (e.g. image pixel (200, 150) → screen coordinate ({}, {}))",
            (200.0 * k).round() as i64 + origin.x as i64,
            (150.0 * k).round() as i64 + origin.y as i64,
        ));
    }
    if origin != Point::new(0, 0) {
        v.push(format!(
            "Image Origin: image pixel (0,0) is screen ({},{}); screen_x = {} + image_x{}, screen_y = {} + image_y{}",
            origin.x,
            origin.y,
            origin.x,
            if (k - 1.0).abs() < 1e-9 { String::new() } else { format!(" × {}", (k * 1e6).round() / 1e6) },
            origin.y,
            if (k - 1.0).abs() < 1e-9 { String::new() } else { format!(" × {}", (k * 1e6).round() / 1e6) },
        ));
    }
    v
}

pub fn rect_str(r: &Rect) -> String {
    format!("({},{},{},{})", r.left, r.top, r.right, r.bottom)
}
