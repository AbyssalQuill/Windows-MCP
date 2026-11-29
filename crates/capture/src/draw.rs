//! Annotation drawing straight into the BGRA buffer: id boxes with bitmap
//! digit labels, cursor ring + crosshair, grid.

use wm_core::{Point, Rect};

use crate::{Annotation, Frame};

/// 5x7 digit glyphs, one byte per row, bit 4 = leftmost column.
const DIGITS: [[u8; 7]; 10] = [
    [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
];

/// Deterministic, well-separated colour per id (golden-angle hue walk,
/// darkish so white digits stay readable). Returns [r, g, b].
pub fn id_color(id: u32) -> [u8; 3] {
    let h = (id as f64 * 0.618_033_988_75 + 0.11).fract() * 6.0;
    let (s, v) = (0.85, 0.78);
    let c = v * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let f = |t: f64| ((t + m) * 255.0).round() as u8;
    [f(r), f(g), f(b)]
}

struct Canvas<'a> {
    buf: &'a mut [u8],
    w: i32,
    h: i32,
}

impl Canvas<'_> {
    fn put(&mut self, x: i32, y: i32, rgb: [u8; 3], a: f32) {
        if x < 0 || y < 0 || x >= self.w || y >= self.h || a <= 0.0 {
            return;
        }
        let i = (y as usize * self.w as usize + x as usize) * 4;
        let p = &mut self.buf[i..i + 4];
        let a = a.min(1.0);
        for (c, v) in [rgb[2], rgb[1], rgb[0]].into_iter().enumerate() {
            p[c] = (p[c] as f32 * (1.0 - a) + v as f32 * a + 0.5) as u8;
        }
        p[3] = 255;
    }
    fn fill(&mut self, r: Rect, rgb: [u8; 3]) {
        let r = r.intersect(&Rect::new(0, 0, self.w, self.h));
        let px = [rgb[2], rgb[1], rgb[0], 255];
        for y in r.top..r.bottom {
            let o = (y as usize * self.w as usize + r.left as usize) * 4;
            crate::pixels::fill(&mut self.buf[o..o + r.width() as usize * 4], px);
        }
    }
    fn outline(&mut self, r: Rect, t: i32, rgb: [u8; 3]) {
        self.fill(Rect::new(r.left, r.top, r.right, r.top + t), rgb);
        self.fill(Rect::new(r.left, r.bottom - t, r.right, r.bottom), rgb);
        self.fill(Rect::new(r.left, r.top, r.left + t, r.bottom), rgb);
        self.fill(Rect::new(r.right - t, r.top, r.right, r.bottom), rgb);
    }
    fn text(&mut self, x: i32, y: i32, s: &str, k: i32, rgb: [u8; 3]) {
        let mut cx = x;
        for ch in s.bytes().filter(u8::is_ascii_digit) {
            let g = &DIGITS[(ch - b'0') as usize];
            for (row, bits) in g.iter().enumerate() {
                for col in 0..5 {
                    if bits & (0x10 >> col) != 0 {
                        self.fill(Rect::from_xywh(cx + col * k, y + row as i32 * k, k, k), rgb);
                    }
                }
            }
            cx += 6 * k;
        }
    }
    /// Anti-aliased ring of radius r and thickness t.
    fn ring(&mut self, c: Point, r: f32, t: f32, rgb: [u8; 3]) {
        let e = (r + t).ceil() as i32 + 1;
        for y in c.y - e..=c.y + e {
            for x in c.x - e..=c.x + e {
                let d = (((x - c.x) * (x - c.x) + (y - c.y) * (y - c.y)) as f32).sqrt();
                let cov = (t / 2.0 + 0.5 - (d - r).abs()).clamp(0.0, 1.0);
                self.put(x, y, rgb, cov);
            }
        }
    }
}

pub fn label_size(text_len: usize, k: i32) -> (i32, i32) {
    let pad = k + 1;
    (text_len as i32 * 6 * k - k + 2 * pad, 7 * k + 2 * pad)
}

pub fn annotate(frame: &mut Frame, ann: &Annotation, scale: f64) {
    let (w, h) = (frame.width as i32, frame.height as i32);
    if w == 0 || h == 0 {
        return;
    }
    let s = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let o = frame.origin;
    let map = |x: i32, y: i32| (((x - o.x) as f64 * s).round() as i32, ((y - o.y) as f64 * s).round() as i32);
    let mut cv = Canvas { buf: &mut frame.bgra, w, h };
    if let Some((cols, rows)) = ann.grid {
        let g = [200, 200, 200];
        for i in 1..cols.max(1) as i32 {
            let x = (w as i64 * i as i64 / cols as i64) as i32;
            cv.fill(Rect::new(x, 0, x + 1, h), g);
        }
        for i in 1..rows.max(1) as i32 {
            let y = (h as i64 * i as i64 / rows as i64) as i32;
            cv.fill(Rect::new(0, y, w, y + 1), g);
        }
    }
    let k = if h >= 600 { 2 } else { 1 };
    for &(r, id) in &ann.boxes {
        let (x0, y0) = map(r.left, r.top);
        let (x1, y1) = map(r.right, r.bottom);
        let b = Rect::new(x0.clamp(0, w - 1), y0.clamp(0, h - 1), x1.clamp(0, w), y1.clamp(0, h));
        if b.width() < 2 || b.height() < 2 {
            continue;
        }
        let col = id_color(id);
        cv.outline(b, 2, col);
        let txt = id.to_string();
        let (lw, lh) = label_size(txt.len(), k);
        let mut lx = b.right - lw;
        let mut ly = b.top - lh - 2;
        if ly < 0 {
            ly = b.bottom + 2;
        }
        lx = lx.clamp(0, (w - lw).max(0));
        ly = ly.clamp(0, (h - lh).max(0));
        cv.fill(Rect::from_xywh(lx, ly, lw, lh), col);
        cv.text(lx + k + 1, ly + k + 1, &txt, k, [255, 255, 255]);
    }
    if let Some(p) = ann.cursor {
        let (cx, cy) = map(p.x, p.y);
        let red = [255, 0, 0];
        cv.ring(Point::new(cx, cy), 15.0, 3.0, red);
        cv.fill(Rect::new(cx - 15, cy - 1, cx + 16, cy + 1), red);
        cv.fill(Rect::new(cx - 1, cy - 15, cx + 1, cy + 16), red);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colors_deterministic_and_distinct() {
        assert_eq!(id_color(7), id_color(7));
        assert_ne!(id_color(1), id_color(2));
        assert_ne!(id_color(2), id_color(3));
    }
    #[test]
    fn draws_box_label_cursor() {
        let mut f = Frame { width: 200, height: 100, bgra: vec![0; 200 * 100 * 4], origin: Point::new(100, 100), backend: String::new() };
        let ann = Annotation { boxes: vec![(Rect::new(120, 130, 180, 170), 42)], cursor: Some(Point::new(250, 150)), grid: Some((2, 2)) };
        annotate(&mut f, &ann, 1.0);
        let px = |x: usize, y: usize| &f.bgra[(y * 200 + x) * 4..(y * 200 + x) * 4 + 4];
        let c = id_color(42);
        assert_eq!(px(20, 50), &[c[2], c[1], c[0], 255]); // left edge of box
        assert_eq!(px(100, 10), &[200, 200, 200, 255]); // vertical grid line
        assert_eq!(px(150, 50), &[0, 0, 255, 255]); // cursor centre (crosshair)
        assert_eq!(px(40, 60), &[0, 0, 0, 0]); // box interior untouched
    }
}
