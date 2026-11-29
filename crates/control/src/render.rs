//! Overlay pixel art and animation math (DESIGN.md §3), pure Rust, no Win32.
//! Every buffer is premultiplied BGRA, top-down. The border strips are
//! pre-rendered once per monitor in 2 colours x 3 variants (base, sheen,
//! pulse); a frame is an integer blend of those over the dirty lines only.

use std::f32::consts::PI;

pub const ORANGE: [u8; 3] = [0xFF, 0xBE, 0x82];
pub const CORAL: [u8; 3] = [0xD9, 0x77, 0x57];
const SHEEN: [u8; 3] = [0xFF, 0xF4, 0xE6];
const PULSE: [u8; 3] = [0xFF, 0xF1, 0xE0];
const EDGE_ORANGE: [u8; 3] = [0xFF, 0xD9, 0xB3];

/// Breathing period, sheen lap, pulse timings (seconds / ms).
pub const BREATH_S: f64 = 3.2;
pub const SHEEN_LAP_S: f64 = 7.0;
pub const PULSE_UP_MS: f64 = 70.0;
pub const PULSE_HOLD_MS: f64 = 40.0;
pub const PULSE_DOWN_MS: f64 = 260.0;

fn f3(c: [u8; 3]) -> [f32; 3] {
    [c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0]
}
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}
fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}
pub fn ease_out_cubic(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    1.0 - (1.0 - x).powi(3)
}
pub fn smoothstep(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Global border opacity at `t` seconds after show: 1.0 -> 0.62 -> 1.0 over 3.2 s.
pub fn breath(t: f64) -> f64 {
    0.62 + 0.38 * (1.0 + (2.0 * std::f64::consts::PI * t / BREATH_S).cos()) / 2.0
}

/// Capture pulse level 0..1 at `dt_ms` after it started from level `from`.
pub fn pulse_level(dt_ms: f64, from: f64) -> f64 {
    if dt_ms < 0.0 {
        from
    } else if dt_ms < PULSE_UP_MS {
        let u = dt_ms / PULSE_UP_MS;
        from + (1.0 - from) * (1.0 - (1.0 - u) * (1.0 - u))
    } else if dt_ms < PULSE_UP_MS + PULSE_HOLD_MS {
        1.0
    } else {
        1.0 - ease_out_cubic((dt_ms - PULSE_UP_MS - PULSE_HOLD_MS) / PULSE_DOWN_MS)
    }
}
pub fn pulse_total_ms() -> f64 {
    PULSE_UP_MS + PULSE_HOLD_MS + PULSE_DOWN_MS
}

// ------------------------------------------------------------------ border

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Top,
    Bottom,
    Left,
    Right,
}

/// Strip rectangle in monitor-local pixels.
#[derive(Clone, Copy, Debug)]
pub struct StripGeom {
    pub side: Side,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub fn border_depth(mw: i32, mh: i32, scale: f64) -> i32 {
    ((48.0 * scale).round() as i32).min(mw / 2).min(mh / 2).max(2)
}

/// Top/bottom strips own the corners; the side strips never overlap them.
pub fn strip_geoms(mw: i32, mh: i32, b: i32) -> [StripGeom; 4] {
    [
        StripGeom { side: Side::Top, x: 0, y: 0, w: mw, h: b },
        StripGeom { side: Side::Right, x: mw - b, y: b, w: b, h: mh - 2 * b },
        StripGeom { side: Side::Bottom, x: 0, y: mh - b, w: mw, h: b },
        StripGeom { side: Side::Left, x: 0, y: b, w: b, h: mh - 2 * b },
    ]
}

struct Look {
    glow: [f32; 3],
    glow_mul: f32,
    edge: [f32; 3],
    edge_a: f32,
}

fn looks(base: [u8; 3]) -> [Look; 3] {
    let g = f3(base);
    let edge = if base == ORANGE { f3(EDGE_ORANGE) } else { lerp3(g, [1.0, 0.96, 0.92], 0.45) };
    [
        Look { glow: g, glow_mul: 1.0, edge, edge_a: 200.0 / 255.0 },
        Look {
            glow: lerp3(g, f3(SHEEN), 0.35),
            glow_mul: 1.12,
            edge: lerp3(edge, f3(SHEEN), 0.35),
            edge_a: 215.0 / 255.0,
        },
        Look {
            glow: lerp3(g, f3(PULSE), 0.45),
            glow_mul: 1.25,
            edge: lerp3(edge, f3(PULSE), 0.45),
            edge_a: (200.0 * 1.25f32).min(255.0) / 255.0,
        },
    ]
}

/// 512-entry table: (glow alpha byte | edge flag << 8) -> premultiplied BGRA.
fn lut(l: &Look) -> Vec<[u8; 4]> {
    (0..512u32)
        .map(|i| {
            let ag = clamp01((i & 255) as f32 / 255.0 * l.glow_mul);
            let ea = if i >> 8 != 0 { l.edge_a } else { 0.0 };
            let a = ea + ag * (1.0 - ea);
            let ch = |k: usize| l.edge[k] * ea + l.glow[k] * ag * (1.0 - ea);
            let q = |v: f32| (v * 255.0).round().clamp(0.0, 255.0) as u8;
            let a8 = q(a);
            [q(ch(2)).min(a8), q(ch(1)).min(a8), q(ch(0)).min(a8), a8]
        })
        .collect()
}

/// Glow alpha at depth `d` px from the edge: 240*(1-d/(B-1))^1.4.
pub fn glow_alpha(d: f32, b: i32) -> f32 {
    let dd = (b - 1).max(1) as f32;
    if d >= dd { 0.0 } else { 240.0 * (1.0 - d.max(0.0) / dd).powf(1.4) }
}

/// Per-pixel table index for one strip: glow alpha from a rounded-rect
/// distance field (inner corners radius `r`), plus the 1 px edge line flag.
fn index_map(g: &StripGeom, mw: i32, mh: i32, b: i32, r: f32) -> Vec<u16> {
    let d = (b - 1).max(1) as f32;
    // Inner boundary (alpha 0) as a rounded rect in pixel-centre coordinates.
    let (x0, y0, x1, y1) = (d + 0.5, d + 0.5, mw as f32 - d - 0.5, mh as f32 - d - 0.5);
    let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (hx, hy) = ((x1 - x0) / 2.0, (y1 - y0) / 2.0);
    let r = r.min(hx).min(hy).max(0.0);
    let mut lutv = [0u8; 1025];
    for (i, v) in lutv.iter_mut().enumerate() {
        *v = glow_alpha(i as f32 / 1024.0 * d, b).round() as u8;
    }
    let mut out = Vec::with_capacity((g.w * g.h) as usize);
    for j in 0..g.h {
        let gy = g.y + j;
        let py = gy as f32 + 0.5;
        for i in 0..g.w {
            let gx = g.x + i;
            let px = gx as f32 + 0.5;
            let qx = (px - cx).abs() - (hx - r);
            let qy = (py - cy).abs() - (hy - r);
            let sd = if qx > 0.0 && qy > 0.0 { (qx * qx + qy * qy).sqrt() } else { qx.max(qy) } - r;
            let depth = (d - sd).max(0.0);
            let a = if depth >= d { 0 } else { lutv[((depth / d) * 1024.0) as usize] };
            let edge = gx == 0 || gy == 0 || gx == mw - 1 || gy == mh - 1;
            out.push(a as u16 | (edge as u16) << 8);
        }
    }
    out
}

pub struct StripArt {
    pub g: StripGeom,
    /// [colour 0=orange 1=coral][0=base 1=sheen 2=pulse]
    pub sets: [[Vec<u8>; 3]; 2],
    /// Perimeter coordinate (clockwise from the top-left corner) per line:
    /// columns for top/bottom, rows for left/right.
    pub s_line: Vec<f32>,
}

impl StripArt {
    pub fn horizontal(&self) -> bool {
        matches!(self.g.side, Side::Top | Side::Bottom)
    }
    pub fn lines(&self) -> usize {
        if self.horizontal() { self.g.w as usize } else { self.g.h as usize }
    }
}

pub struct BorderArt {
    pub mw: i32,
    pub mh: i32,
    pub b: i32,
    pub perim: f32,
    pub strips: Vec<StripArt>,
}

impl BorderArt {
    pub fn new(mw: i32, mh: i32, scale: f64) -> BorderArt {
        let b = border_depth(mw, mh, scale);
        let r = (14.0 * scale) as f32;
        let luts: Vec<Vec<[u8; 4]>> = [ORANGE, CORAL].iter().flat_map(|c| looks(*c).map(|l| lut(&l))).collect();
        let (fw, fh) = (mw as f32, mh as f32);
        let strips = strip_geoms(mw, mh, b)
            .iter()
            .filter(|g| g.w > 0 && g.h > 0)
            .map(|g| {
                let idx = index_map(g, mw, mh, b, r);
                let render = |k: usize| -> Vec<u8> {
                    let mut v = vec![0u8; idx.len() * 4];
                    for (px, &i) in v.chunks_exact_mut(4).zip(&idx) {
                        px.copy_from_slice(&luts[k][i as usize]);
                    }
                    v
                };
                let sets = [[render(0), render(1), render(2)], [render(3), render(4), render(5)]];
                let s_line = match g.side {
                    Side::Top => (0..g.w).map(|i| (g.x + i) as f32 + 0.5).collect(),
                    Side::Right => (0..g.h).map(|j| fw + (g.y + j) as f32 + 0.5).collect(),
                    Side::Bottom => (0..g.w).map(|i| fw + fh + (fw - (g.x + i) as f32 - 0.5)).collect(),
                    Side::Left => (0..g.h).map(|j| 2.0 * fw + fh + (fh - (g.y + j) as f32 - 0.5)).collect(),
                };
                StripArt { g: *g, sets, s_line }
            })
            .collect();
        BorderArt { mw, mh, b, perim: 2.0 * (fw + fh), strips }
    }
}

/// Frame parameters for the border.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mix {
    /// Colour: 0 = AI orange, 1 = takeover-pending coral.
    pub c: f32,
    /// Capture pulse level 0..1.
    pub p: f32,
    /// Sheen centre as a fraction of the perimeter (clockwise from top-left).
    pub sheen: f32,
}

#[derive(Default)]
pub struct ComposeState {
    valid: bool,
    last_c: u32,
    last_wp: u32,
    last_band: Option<(usize, usize)>,
    wbytes: Vec<u16>,
    mix: [Vec<u8>; 3],
}

impl ComposeState {
    pub fn invalidate(&mut self) {
        self.valid = false;
    }
    /// The buffer holds the plain base art (orange, no sheen, no pulse).
    pub fn mark_base(&mut self) {
        self.valid = true;
        self.last_c = 0;
        self.last_wp = 0;
        self.last_band = None;
    }
    pub fn is_base(&self) -> bool {
        self.valid && self.last_c == 0 && self.last_wp == 0 && self.last_band.is_none()
    }
}

/// Sheen weight per line in 0..=256 (raised cosine, 18 % of the perimeter long).
fn sheen_weights(s_line: &[f32], perim: f32, center: f32, out: &mut Vec<u32>) {
    let half = 0.09 * perim;
    let c = center.rem_euclid(1.0) * perim;
    out.clear();
    out.extend(s_line.iter().map(|&s| {
        let mut d = (s - c).abs();
        if d > perim / 2.0 {
            d = perim - d;
        }
        if d >= half { 0 } else { (128.0 * (1.0 + (PI * d / half).cos())).round() as u32 }
    }));
}

// Integer blend kernels on u16 lanes (vectorise to 8/16 lanes): weights are
// 0..=256, a*(256-t) + b*t <= 65280 fits u16.

#[inline]
fn lerp_u(out: &mut [u8], a: &[u8], b: &[u8], t: u16) {
    let n = out.len();
    let (a, b) = (&a[..n], &b[..n]);
    let it = 256 - t;
    for i in 0..n {
        out[i] = ((a[i] as u16 * it + b[i] as u16 * t) >> 8) as u8;
    }
}

#[inline]
fn lerp_w(out: &mut [u8], a: &[u8], b: &[u8], w: &[u16]) {
    let n = out.len();
    let (a, b, w) = (&a[..n], &b[..n], &w[..n]);
    for i in 0..n {
        out[i] = ((a[i] as u16 * (256 - w[i]) + b[i] as u16 * w[i]) >> 8) as u8;
    }
}

#[inline]
fn lerp_w_u(out: &mut [u8], b: &[u8], s: &[u8], p: &[u8], w: &[u16], wp: u16) {
    let n = out.len();
    let (b, s, p, w) = (&b[..n], &s[..n], &p[..n], &w[..n]);
    let iwp = 256 - wp;
    for i in 0..n {
        let t = (b[i] as u16 * (256 - w[i]) + s[i] as u16 * w[i]) >> 8;
        out[i] = ((t * iwp + p[i] as u16 * wp) >> 8) as u8;
    }
}

/// Dirty rectangle in strip pixels (x0, y0, x1, y1).
pub type Dirty = (i32, i32, i32, i32);

struct Srcs<'a> {
    art: &'a StripArt,
    ct: u16,
    wp: u16,
}

impl Srcs<'_> {
    /// Source bytes of variant `k` for [off, off+len), cross-faded into `tmp` when needed.
    fn get<'b>(&'b self, k: usize, off: usize, len: usize, tmp: &'b mut Vec<u8>) -> &'b [u8] {
        let a = &self.art.sets[0][k][off..off + len];
        match self.ct {
            0 => a,
            256 => &self.art.sets[1][k][off..off + len],
            t => {
                tmp.resize(len, 0);
                lerp_u(tmp, a, &self.art.sets[1][k][off..off + len], t);
                tmp
            }
        }
    }
    /// One contiguous span: `w` = per-byte sheen weights, or None outside the band.
    fn span(&self, out: &mut [u8], off: usize, w: Option<&[u16]>, mix: &mut [Vec<u8>; 3]) {
        let len = out.len();
        let [m0, m1, m2] = mix;
        let b = self.get(0, off, len, m0);
        match (w, self.wp) {
            (None, 0) => out.copy_from_slice(b),
            (None, wp) => lerp_u(out, b, self.get(2, off, len, m2), wp),
            (Some(w), 0) => lerp_w(out, b, self.get(1, off, len, m1), w),
            (Some(w), wp) => lerp_w_u(out, b, self.get(1, off, len, m1), self.get(2, off, len, m2), w, wp),
        }
    }
}

/// Compose one strip frame into `out` (the strip's DIB bits). Only lines
/// that changed since the previous call are written (the sheen band, plus
/// everything while the pulse or the colour cross-fade moves). Returns
/// None when nothing changed.
pub fn compose(art: &StripArt, out: &mut [u8], m: &Mix, perim: f32, st: &mut ComposeState, ws: &mut Vec<u32>) -> Option<Dirty> {
    let n = art.lines();
    sheen_weights(&art.s_line, perim, m.sheen, ws);
    let band = ws.iter().position(|&w| w > 0).map(|lo| (lo, n - ws.iter().rev().position(|&w| w > 0).unwrap()));
    // 33 pulse levels: content re-uploads only when the level changes (the
    // constant alpha carries the rest of the ramp smoothly).
    let wp = (m.p.clamp(0.0, 1.0) * 32.0).round() as u32 * 8;
    let ct = (m.c.clamp(0.0, 1.0) * 256.0).round() as u32;
    let full = !st.valid || wp != st.last_wp || ct != st.last_c;
    let range = if full {
        Some((0, n))
    } else {
        match (band, st.last_band) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (a, b) => a.or(b),
        }
    };
    st.valid = true;
    st.last_wp = wp;
    st.last_c = ct;
    st.last_band = band;
    let (lo, hi) = range?;
    let (w, h) = (art.g.w as usize, art.g.h as usize);
    let src = Srcs { art, ct: ct as u16, wp: wp as u16 };
    let (blo, bhi) = band.map_or((hi, hi), |(a, b)| (a.clamp(lo, hi), b.clamp(lo, hi)));
    let mut wb = std::mem::take(&mut st.wbytes);
    let mut mix = std::mem::take(&mut st.mix);
    let dirty = if art.horizontal() {
        wb.clear();
        wb.extend(ws[blo..bhi].iter().flat_map(|&x| [x as u16; 4]));
        let wb16 = &wb;
        for y in 0..h {
            let row = y * w * 4;
            for (a, b, sheen) in [(lo, blo, false), (blo, bhi, true), (bhi, hi, false)] {
                if b > a {
                    let off = row + a * 4;
                    let o = &mut out[off..off + (b - a) * 4];
                    src.span(o, off, sheen.then_some(wb16.as_slice()), &mut mix);
                }
            }
        }
        (lo as i32, 0, hi as i32, h as i32)
    } else {
        let mut wrow = vec![0u16; w * 4];
        for (y, &wy) in ws.iter().enumerate().take(hi).skip(lo) {
            let off = y * w * 4;
            let o = &mut out[off..off + w * 4];
            if wy == 0 {
                src.span(o, off, None, &mut mix);
            } else {
                wrow.fill(wy as u16);
                src.span(o, off, Some(&wrow), &mut mix);
            }
        }
        (0, lo as i32, w as i32, hi as i32)
    };
    st.wbytes = wb;
    st.mix = mix;
    Some(dirty)
}

// ------------------------------------------------------------------ arrow

pub struct Sprite {
    pub w: i32,
    pub h: i32,
    /// Hotspot (arrow tip) inside the sprite.
    pub hot: (i32, i32),
    pub px: Vec<u8>,
}

/// Arrow outline at 100 % (tip at the origin, about 30 px tall).
const ARROW: [(f32, f32); 7] =
    [(0.0, 0.0), (0.0, 25.5), (6.2, 19.6), (10.4, 29.4), (14.6, 27.6), (10.5, 18.3), (18.4, 18.3)];

fn seg_dist(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (vx, vy) = (b.0 - a.0, b.1 - a.1);
    let (wx, wy) = (p.0 - a.0, p.1 - a.1);
    let t = ((wx * vx + wy * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
    (wx - vx * t).hypot(wy - vy * t)
}

/// Signed distance to a polygon (negative inside) and the index of the nearest edge.
fn poly_sdf(p: (f32, f32), pts: &[(f32, f32)]) -> (f32, usize) {
    let mut d = f32::MAX;
    let mut edge = 0;
    let mut inside = false;
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        let di = seg_dist(p, a, b);
        if di < d {
            d = di;
            edge = i;
        }
        if (a.1 > p.1) != (b.1 > p.1) && p.0 < (b.0 - a.0) * (p.1 - a.1) / (b.1 - a.1) + a.0 {
            inside = !inside;
        }
    }
    (if inside { -d } else { d }, edge)
}

/// Straight-alpha "over".
fn over(dst: &mut [f32; 4], c: [f32; 3], a: f32) {
    if a <= 0.0 {
        return;
    }
    let oa = a + dst[3] * (1.0 - a);
    if oa <= 0.0 {
        return;
    }
    for k in 0..3 {
        dst[k] = (c[k] * a + dst[k] * dst[3] * (1.0 - a)) / oa;
    }
    dst[3] = oa;
}

fn premul_px(px: [f32; 4]) -> [u8; 4] {
    let a = clamp01(px[3]);
    let q = |v: f32| (clamp01(v) * a * 255.0).round() as u8;
    [q(px[2]), q(px[1]), q(px[0]), (a * 255.0).round() as u8]
}

/// White-gold AI arrow (DESIGN §3): gradient fill, 1.6 px gold outline,
/// upper-left inner highlight, soft drop shadow and a faint orange glow.
/// Anti-aliased analytically from the polygon distance field, 64x64 x scale.
pub fn arrow(scale: f64) -> Sprite {
    let s = scale as f32;
    let size = (64.0 * scale).round() as i32;
    let hot = ((10.0 * scale).round() as i32, (8.0 * scale).round() as i32);
    let pts: Vec<(f32, f32)> = ARROW.iter().map(|&(x, y)| (hot.0 as f32 + x * s, hot.1 as f32 + y * s)).collect();
    let height = 29.4 * s;
    let outline = 1.6 * s;
    let round = 0.55 * s;
    let (sox, soy, sigma) = (1.5 * s, 2.5 * s, 1.5 * s);
    let gold = f3([0xC9, 0x97, 0x3A]);
    let hi = f3([0xF6, 0xD5, 0x8A]);
    let glow = f3(ORANGE);
    let top = [1.0, 1.0, 1.0];
    let bottom = f3([0xFF, 0xF2, 0xD2]);
    let mut px = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let p = (x as f32 + 0.5, y as f32 + 0.5);
            let (sd0, edge) = poly_sdf(p, &pts);
            let sd = sd0 - round;
            let (sds, _) = poly_sdf((p.0 - sox, p.1 - soy), &pts);
            let mut c = [0.0f32; 4];
            // faint outer glow
            let g = if sd > 0.0 { (-(sd / (3.2 * s)).powi(2)).exp() } else { 1.0 };
            over(&mut c, glow, 0.22 * g);
            // drop shadow (logistic approximation of a gaussian-blurred edge)
            let sh = 1.0 / (1.0 + (1.702 * (sds - round) / sigma).exp());
            over(&mut c, [0.0; 3], 0.32 * sh);
            // outline + fill, analytic 1 px anti-aliasing
            let cov_out = clamp01(0.5 - sd);
            let cov_in = clamp01(0.5 - (sd + outline));
            if cov_out > 0.0 {
                over(&mut c, gold, cov_out);
                let t = clamp01((p.1 - hot.1 as f32) / height);
                over(&mut c, lerp3(top, bottom, t), cov_in);
                // 1 px highlight just inside the outline on the upper-left side
                if edge == 0 || edge == 6 {
                    let band = clamp01(1.0 - ((sd + outline + 0.5).abs() - 0.5).max(0.0));
                    let fade = clamp01(1.15 - t * 1.6);
                    over(&mut c, hi, band * fade * 0.9);
                }
            }
            px.extend(premul_px(c));
        }
    }
    Sprite { w: size, h: size, hot, px }
}

/// Click ripple rings into a `size`x`size` premultiplied buffer centred on
/// the click point. `rings` holds each ring's progress 0..1 (values outside
/// that range are not drawn). Ring: radius 0 -> 22 px x scale (ease-out),
/// alpha 180 -> 0, gold #E8B65A.
pub fn ripple(out: &mut [u8], size: i32, scale: f64, rings: &[f64]) {
    let s = scale as f32;
    let col = f3([0xE8, 0xB6, 0x5A]);
    let c = size as f32 / 2.0;
    let rs: Vec<(f32, f32, f32)> = rings
        .iter()
        .filter(|t| (0.0..1.0).contains(*t))
        .map(|&t| {
            let r = (22.0 * scale * ease_out_cubic(t)) as f32;
            let a = (180.0 / 255.0) * (1.0 - t as f32);
            let wdt = (2.2 - 0.9 * t as f32) * s;
            (r, a, wdt)
        })
        .collect();
    for y in 0..size {
        for x in 0..size {
            let d = (x as f32 + 0.5 - c).hypot(y as f32 + 0.5 - c);
            let mut px = [0.0f32; 4];
            for &(r, a, wdt) in &rs {
                let cov = clamp01(wdt / 2.0 + 0.5 - (d - r).abs());
                let fill = if d < r { 0.10 * (d / r.max(1.0)) } else { 0.0 };
                over(&mut px, col, a * fill);
                over(&mut px, col, a * cov);
            }
            let i = ((y * size + x) * 4) as usize;
            out[i..i + 4].copy_from_slice(&premul_px(px));
        }
    }
}

// ------------------------------------------------------------------ motion

/// How the AI arrow reaches a new point. Real input never waits for the arrow, so this only
/// changes what the user sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorSpeed {
    /// Glides smoothly at a pace the eye can follow (default).
    Normal,
    /// Jumps straight to the target; click ripples play at once.
    Instant,
}

impl CursorSpeed {
    pub fn parse(text: &str) -> Option<CursorSpeed> {
        match text.trim().to_ascii_lowercase().as_str() {
            "normal" | "普通" | "普通档" => Some(CursorSpeed::Normal),
            "instant" | "瞬时" | "瞬时档" => Some(CursorSpeed::Instant),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            CursorSpeed::Normal => "normal",
            CursorSpeed::Instant => "instant",
        }
    }
}

// 0 = not read yet (WINMCP_CURSOR_SPEED decides), 1 = normal, 2 = instant.
static CURSOR_SPEED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn cursor_speed() -> CursorSpeed {
    use std::sync::atomic::Ordering::Relaxed;
    match CURSOR_SPEED.load(Relaxed) {
        1 => CursorSpeed::Normal,
        2 => CursorSpeed::Instant,
        _ => {
            let speed = wm_core::util::env_str("WINMCP_CURSOR_SPEED")
                .and_then(|s| CursorSpeed::parse(&s))
                .unwrap_or(CursorSpeed::Normal);
            set_cursor_speed(speed);
            speed
        }
    }
}

pub fn set_cursor_speed(speed: CursorSpeed) {
    let v = match speed {
        CursorSpeed::Normal => 1,
        CursorSpeed::Instant => 2,
    };
    CURSOR_SPEED.store(v, std::sync::atomic::Ordering::Relaxed);
}

/// Glide duration for a distance in px: clamp(220 + 0.12*dist, 260, 520) ms. Short hops still
/// take about a quarter second, so each one reads as a deliberate move rather than a flick, and a
/// cross-screen move stays about half a second.
pub fn glide_ms(dist: f64) -> f64 {
    (220.0 + 0.12 * dist).clamp(260.0, 520.0)
}

/// Cubic Hermite glide ending at rest. From rest both tangents are zero, which makes it the
/// ease-in-out cubic 3s² − 2s³: the arrow accelerates gently, peaks mid-way and settles without a
/// jolt at either end. When retargeted mid-flight it starts from the current position with the
/// current velocity as its tangent, so neither the position nor the speed jumps.
#[derive(Clone, Copy, Debug)]
pub struct Glide {
    p0: (f64, f64),
    m0: (f64, f64),
    pub p1: (f64, f64),
    t0: u64,
    dur_ns: u64,
}

impl Glide {
    pub fn new(from: (f64, f64), vel: (f64, f64), to: (f64, f64), now: u64) -> Glide {
        Glide::paced(from, vel, to, now, 0)
    }

    /// Like `new`, with `backlog` more targets already waiting. Real input never waits for the
    /// arrow, so after a burst of clicks it would trail far behind; each waiting target divides
    /// the glide time by one more, down to 120 ms.
    pub fn paced(from: (f64, f64), vel: (f64, f64), to: (f64, f64), now: u64, backlog: usize) -> Glide {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let dist = dx.hypot(dy);
        let dur = (glide_ms(dist) / (1 + backlog) as f64).max(120.0) / 1000.0;
        // The tangent is the current velocity in curve units (px per whole glide). A sharp turn
        // at speed would overshoot far past the new target, so the carried speed is capped.
        let (mut vx, mut vy) = (vel.0 * dur, vel.1 * dur);
        let vl = vx.hypot(vy);
        let cap = 1.5 * dist + 30.0;
        if vl > cap {
            vx *= cap / vl;
            vy *= cap / vl;
        }
        Glide { p0: from, m0: (vx, vy), p1: to, t0: now, dur_ns: (dur * 1e9) as u64 }
    }
    fn s(&self, now: u64) -> f64 {
        (now.saturating_sub(self.t0) as f64 / self.dur_ns.max(1) as f64).clamp(0.0, 1.0)
    }
    pub fn pos(&self, now: u64) -> (f64, f64) {
        let s = self.s(now);
        let (s2, s3) = (s * s, s * s * s);
        let h00 = 2.0 * s3 - 3.0 * s2 + 1.0;
        let h10 = s3 - 2.0 * s2 + s;
        let h01 = -2.0 * s3 + 3.0 * s2;
        (
            h00 * self.p0.0 + h10 * self.m0.0 + h01 * self.p1.0,
            h00 * self.p0.1 + h10 * self.m0.1 + h01 * self.p1.1,
        )
    }
    /// Velocity in px/s.
    pub fn vel(&self, now: u64) -> (f64, f64) {
        let s = self.s(now);
        if s >= 1.0 {
            return (0.0, 0.0);
        }
        let d00 = 6.0 * s * s - 6.0 * s;
        let d10 = 3.0 * s * s - 4.0 * s + 1.0;
        let d01 = -6.0 * s * s + 6.0 * s;
        let k = 1e9 / self.dur_ns.max(1) as f64;
        (
            (d00 * self.p0.0 + d10 * self.m0.0 + d01 * self.p1.0) * k,
            (d00 * self.p0.1 + d10 * self.m0.1 + d01 * self.p1.1) * k,
        )
    }
    pub fn done(&self, now: u64) -> bool {
        now >= self.t0 + self.dur_ns
    }
    pub fn duration_ms(&self) -> f64 {
        self.dur_ns as f64 / 1e6
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glow_profile() {
        assert_eq!(glow_alpha(0.0, 60).round(), 240.0);
        assert_eq!(glow_alpha(59.0, 60), 0.0);
        assert!(glow_alpha(10.0, 60) > glow_alpha(20.0, 60));
    }

    #[test]
    fn glide_is_ease_in_out_and_continuous() {
        let g = Glide::new((0.0, 0.0), (0.0, 0.0), (1000.0, 0.0), 0);
        assert_eq!(g.duration_ms(), 340.0);
        // Starts and ends at rest, half-way at the midpoint.
        assert_eq!(g.vel(0), (0.0, 0.0));
        assert!(g.vel(g.dur_ns - 1).0.abs() < 1.0);
        let mid = g.dur_ns / 2;
        assert!((g.pos(mid).0 - 500.0).abs() < 1e-6);
        // Peak speed is 1.5x the average: 1000 px / 0.34 s * 1.5.
        assert!((g.vel(mid).0 - 1000.0 / 0.34 * 1.5).abs() < 1.0);
        assert_eq!(g.pos(g.dur_ns), (1000.0, 0.0));
        // Retarget mid-flight: neither the position nor the velocity jumps.
        let (p, v) = (g.pos(mid), g.vel(mid));
        let g2 = Glide::new(p, v, (1500.0, 300.0), mid);
        let (q, w) = (g2.pos(mid), g2.vel(mid));
        assert!((q.0 - p.0).abs() < 1e-9 && (q.1 - p.1).abs() < 1e-9);
        let same = (w.0 - v.0).abs() < 1.0 && (w.1 - v.1).abs() < 1.0;
        assert!(same, "velocity jumped from {v:?} to {w:?}");
        assert_eq!(g2.pos(mid + g2.dur_ns), (1500.0, 300.0));
        // A backlog of queued targets shortens each glide, down to 120 ms.
        assert_eq!(Glide::paced((0.0, 0.0), (0.0, 0.0), (1000.0, 0.0), 0, 1).duration_ms(), 170.0);
        assert_eq!(Glide::paced((0.0, 0.0), (0.0, 0.0), (10.0, 0.0), 0, 7).duration_ms(), 120.0);
        assert_eq!(glide_ms(0.0), 260.0);
        assert_eq!(glide_ms(5000.0), 520.0);
    }

    #[test]
    fn cursor_speed_names() {
        assert_eq!(CursorSpeed::parse(" Instant "), Some(CursorSpeed::Instant));
        assert_eq!(CursorSpeed::parse("普通档"), Some(CursorSpeed::Normal));
        assert_eq!(CursorSpeed::parse("fast"), None);
    }

    #[test]
    fn pulse_shape() {
        assert_eq!(pulse_level(0.0, 0.0), 0.0);
        assert_eq!(pulse_level(80.0, 0.0), 1.0);
        assert!(pulse_level(200.0, 0.0) < 1.0);
        assert!(pulse_level(pulse_total_ms(), 0.0).abs() < 1e-9);
        assert!((pulse_level(0.0, 0.6) - 0.6).abs() < 1e-9, "restart from the current level");
        assert!(breath(0.0) > 0.999 && (breath(1.6) - 0.62).abs() < 1e-9);
    }

    #[test]
    fn compose_endpoints_and_dirty() {
        let art = BorderArt::new(400, 300, 1.0);
        let top = &art.strips[0];
        let mut out = vec![0u8; top.sets[0][0].len()];
        let mut st = ComposeState::default();
        let mut ws = Vec::new();
        // sheen parked on the bottom edge: top strip is pure base
        let m = Mix { c: 0.0, p: 0.0, sheen: 0.6 };
        assert!(compose(top, &mut out, &m, art.perim, &mut st, &mut ws).is_some());
        assert_eq!(out, top.sets[0][0]);
        assert!(compose(top, &mut out, &m, art.perim, &mut st, &mut ws).is_none(), "nothing changed");
        let m = Mix { c: 1.0, p: 1.0, sheen: 0.6 };
        compose(top, &mut out, &m, art.perim, &mut st, &mut ws);
        assert_eq!(out, top.sets[1][2]);
        // premultiplied validity everywhere
        let m = Mix { c: 0.4, p: 0.3, sheen: 0.1 };
        compose(top, &mut out, &m, art.perim, &mut st, &mut ws);
        assert!(out.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
    }

    #[test]
    fn arrow_tip_at_hotspot() {
        let a = arrow(1.25);
        assert_eq!(a.w, 80);
        let at = |x: i32, y: i32| a.px[((y * a.w + x) * 4 + 3) as usize];
        assert!(at(a.hot.0, a.hot.1 + 3) > 200, "outline right below the tip");
        assert!(at(a.hot.0 + 5, a.hot.1 + 15) > 250, "opaque body");
        assert!(at(a.w - 2, 2) < 10, "transparent corner");
    }
}
