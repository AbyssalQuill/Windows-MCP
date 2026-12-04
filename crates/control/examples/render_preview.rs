//! Renders the overlay art offline (no windows) to PNG contact sheets in the
//! target dir and prints CPU timings of the per-frame compose.
//!   cargo run -p wm-control --release --example render_preview

use std::time::Instant;

use wm_control::render::{self, BorderArt, ComposeState, Mix};

const W: usize = 1920;
const H: usize = 1080;

fn out_dir() -> std::path::PathBuf {
    let d = std::env::var("CARGO_TARGET_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| "target".into());
    let d = d.join("preview");
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn save(name: &str, w: usize, h: usize, rgb: &[u8]) {
    let p = out_dir().join(name);
    let f = std::fs::File::create(&p).unwrap();
    let mut e = png::Encoder::new(std::io::BufWriter::new(f), w as u32, h as u32);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    e.write_header().unwrap().write_image_data(rgb).unwrap();
    println!("wrote {}", p.display());
}

/// Sample desktop: light app window on the left, dark one on the right, a
/// mid-tone wallpaper gradient in between and some text-like bars.
fn background() -> Vec<u8> {
    let mut v = vec![0u8; W * H * 3];
    for y in 0..H {
        for x in 0..W {
            let i = (y * W + x) * 3;
            let (r, g, b) = if x < 900 {
                if y < 40 { (238, 238, 238) } else { (250, 250, 250) }
            } else if x < 1020 {
                let t = y as f32 / H as f32;
                ((60.0 + 80.0 * t) as u8, (90.0 + 40.0 * t) as u8, (140.0 - 30.0 * t) as u8)
            } else if y < 40 {
                (32, 32, 32)
            } else {
                (24, 24, 28)
            };
            v[i] = r;
            v[i + 1] = g;
            v[i + 2] = b;
            let bar = (y % 28) < 10 && y > 70 && (x % 900) > 60 && (x % 900) < 60 + ((y * 37) % 500);
            if bar && x < 900 {
                v[i] = 60;
                v[i + 1] = 60;
                v[i + 2] = 60;
            } else if bar && x >= 1020 {
                v[i] = 200;
                v[i + 1] = 200;
                v[i + 2] = 205;
            }
        }
    }
    v
}

/// Composite premultiplied BGRA (with constant alpha `sca`) at (ox, oy).
fn over(dst: &mut [u8], dw: usize, ox: usize, oy: usize, w: usize, h: usize, src: &[u8], sca: f32) {
    for y in 0..h {
        for x in 0..w {
            let s = &src[(y * w + x) * 4..(y * w + x) * 4 + 4];
            let a = s[3] as f32 / 255.0 * sca;
            let d = &mut dst[((oy + y) * dw + ox + x) * 3..((oy + y) * dw + ox + x) * 3 + 3];
            for k in 0..3 {
                let sc = s[2 - k] as f32 * sca;
                d[k] = (sc + d[k] as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn screen_with(art: &BorderArt, m: &Mix, sca: f32, bg: &[u8]) -> Vec<u8> {
    let mut img = bg.to_vec();
    let mut ws = Vec::new();
    for s in &art.strips {
        let mut buf = vec![0u8; s.sets[0][0].len()];
        let mut st = ComposeState::default();
        render::compose(s, &mut buf, m, art.perim, &mut st, &mut ws);
        over(&mut img, W, s.g.x as usize, s.g.y as usize, s.g.w as usize, s.g.h as usize, &buf, sca);
    }
    img
}

fn crop(img: &[u8], iw: usize, x0: usize, y0: usize, w: usize, h: usize, zoom: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(w * h * zoom * zoom * 3);
    for y in 0..h * zoom {
        for x in 0..w * zoom {
            let i = ((y0 + y / zoom) * iw + x0 + x / zoom) * 3;
            v.extend_from_slice(&img[i..i + 3]);
        }
    }
    v
}

fn blit(dst: &mut [u8], dw: usize, ox: usize, oy: usize, src: &[u8], w: usize, h: usize) {
    for y in 0..h {
        let d = ((oy + y) * dw + ox) * 3;
        dst[d..d + w * 3].copy_from_slice(&src[y * w * 3..(y + 1) * w * 3]);
    }
}

fn half(img: &[u8], w: usize, h: usize) -> Vec<u8> {
    let (hw, hh) = (w / 2, h / 2);
    let mut v = vec![0u8; hw * hh * 3];
    for y in 0..hh {
        for x in 0..hw {
            for k in 0..3 {
                let s: u32 = [(0, 0), (1, 0), (0, 1), (1, 1)]
                    .iter()
                    .map(|(dx, dy)| img[((2 * y + dy) * w + 2 * x + dx) * 3 + k] as u32)
                    .sum();
                v[(y * hw + x) * 3 + k] = (s / 4) as u8;
            }
        }
    }
    v
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn main() {
    let bg = background();
    let t = Instant::now();
    let art = BorderArt::new(W as i32, H as i32, 1.25);
    let build_ms = t.elapsed().as_secs_f64() * 1e3;
    let t = Instant::now();
    let art4k = BorderArt::new(3840, 2160, 1.5);
    let build4k_ms = t.elapsed().as_secs_f64() * 1e3;
    println!("border depth B={} px, build 1080p@125% {:.2} ms, 4K@150% {:.2} ms", art.b, build_ms, build4k_ms);

    // States: rest (sheen on the far bottom edge), sheen over the top-left
    // corner, capture pulse peak, takeover-pending colour, breath minimum.
    let states: [(&str, Mix, f32); 5] = [
        ("rest", Mix { c: 0.0, p: 0.0, sheen: 0.62 }, 1.0),
        ("sheen", Mix { c: 0.0, p: 0.0, sheen: 0.012 }, 1.0),
        ("pulse", Mix { c: 0.0, p: 1.0, sheen: 0.62 }, 1.0),
        ("pending", Mix { c: 1.0, p: 0.0, sheen: 0.62 }, 1.0),
        ("breath_min", Mix { c: 0.0, p: 0.0, sheen: 0.62 }, 0.62),
    ];
    // Corner sheet: 2x zoom of the top-left 320x200 for each state (5 tiles).
    let (cw, ch, z) = (320usize, 200usize, 2usize);
    let mut sheet = vec![40u8; (cw * z * 3 + 8) * (ch * z * 2 + 4) * 3];
    let sw = cw * z * 3 + 8;
    let mut full = vec![0u8; W * H * 3];
    for (i, (name, m, sca)) in states.iter().enumerate() {
        let img = screen_with(&art, m, *sca, &bg);
        let c = crop(&img, W, 0, 0, cw, ch, z);
        blit(&mut sheet, sw, (i % 3) * (cw * z + 4), (i / 3) * (ch * z + 4), &c, cw * z, ch * z);
        if i < 4 {
            let hf = half(&img, W, H);
            blit(&mut full, W, (i % 2) * W / 2, (i / 2) * H / 2, &hf, W / 2, H / 2);
        }
        if *name == "sheen" {
            save("side_top_sheen.png", W, 160, &crop(&img, W, 0, 0, W, 160, 1));
        }
    }
    save("corners.png", sw, ch * z * 2 + 4, &sheet);
    save("full_states.png", W, H, &full);

    // Arrow on light and dark backgrounds (4x), plus ripple frames (3x).
    let t = Instant::now();
    let arrow = render::arrow(1.25);
    let arrow_ms = t.elapsed().as_secs_f64() * 1e3;
    let n = arrow.w as usize;
    let z = 4usize;
    let aw = n * z * 2 + 4;
    let mut asheet = vec![128u8; aw * n * z * 3];
    for (i, col) in [[246u8, 246, 246], [28, 28, 32]].iter().enumerate() {
        let mut tile: Vec<u8> = (0..n * n).flat_map(|_| *col).collect();
        over(&mut tile, n, 0, 0, n, n, &arrow.px, 1.0);
        let zt = crop(&tile, n, 0, 0, n, n, z);
        blit(&mut asheet, aw, i * (n * z + 4), 0, &zt, n * z, n * z);
    }
    save("arrow.png", aw, n * z, &asheet);
    // Head rotation: a full turn in 45 degree steps (3x, light background).
    {
        let z = 3usize;
        let tilts: [f64; 8] = std::array::from_fn(|i| i as f64 * std::f64::consts::FRAC_PI_4);
        let tw = (n * z + 4) * tilts.len();
        let mut tsheet = vec![128u8; tw * n * z * 3];
        for (i, &tilt) in tilts.iter().enumerate() {
            let sp = render::arrow_pose(1.25, tilt, 1.0, (0.0, 0.0));
            let mut tile: Vec<u8> = (0..n * n).flat_map(|_| [246u8, 246, 246]).collect();
            over(&mut tile, n, 0, 0, n, n, &sp.px, 1.0);
            let zt = crop(&tile, n, 0, 0, n, n, z);
            blit(&mut tsheet, tw, i * (n * z + 4), 0, &zt, n * z, n * z);
        }
        save("arrow_tilts.png", tw, n * z, &tsheet);
    }
    let z = 3usize;
    let rw = (n * z + 4) * 4;
    let mut rsheet = vec![128u8; rw * n * z * 3];
    let mut rbuf = vec![0u8; n * n * 4];
    for (i, (prog, col)) in
        [(0.15, [246u8, 246, 246]), (0.45, [246, 246, 246]), (0.75, [246, 246, 246]), (0.35, [28, 28, 32])]
            .iter()
            .enumerate()
    {
        render::ripple(&mut rbuf, n as i32, 1.25, &[*prog, *prog - 0.41]);
        let mut tile: Vec<u8> = (0..n * n).flat_map(|_| *col).collect();
        over(&mut tile, n, 0, 0, n, n, &rbuf, 1.0);
        // arrow tip at the ripple centre, as on screen
        let (ox, oy) = (n / 2 - arrow.hot.0 as usize, n / 2 - arrow.hot.1 as usize);
        let mut arr = vec![0u8; n * n * 4];
        for y in 0..n - oy {
            for x in 0..n - ox {
                let s = (y * n + x) * 4;
                let d = ((y + oy) * n + x + ox) * 4;
                arr[d..d + 4].copy_from_slice(&arrow.px[s..s + 4]);
            }
        }
        over(&mut tile, n, 0, 0, n, n, &arr, 1.0);
        blit(&mut rsheet, rw, i * (n * z + 4), 0, &crop(&tile, n, 0, 0, n, n, z), n * z, n * z);
    }
    save("ripple.png", rw, n * z, &rsheet);

    // Per-frame compose CPU for all 4 strips (the overlay adds ULW on top).
    let bench = |art: &BorderArt, f: &dyn Fn(usize) -> Mix| -> f64 {
        let mut bufs: Vec<Vec<u8>> = art.strips.iter().map(|s| vec![0u8; s.sets[0][0].len()]).collect();
        let mut sts: Vec<ComposeState> = art.strips.iter().map(|_| ComposeState::default()).collect();
        let mut ws = Vec::new();
        let mut v = Vec::new();
        for i in 0..240 {
            let m = f(i);
            let t = Instant::now();
            for ((s, b), st) in art.strips.iter().zip(&mut bufs).zip(&mut sts) {
                render::compose(s, b, &m, art.perim, st, &mut ws);
            }
            if i > 2 {
                v.push(t.elapsed().as_secs_f64() * 1e3);
            }
        }
        median(v)
    };
    let sheen = |i: usize| Mix { c: 0.0, p: 0.0, sheen: i as f32 / 420.0 };
    let pulse = |i: usize| Mix { c: 0.0, p: ((i % 20) as f32 / 20.0).max(0.01), sheen: i as f32 / 420.0 };
    let fade = |i: usize| Mix { c: ((i % 7) as f32 + 0.5) / 8.0, p: 0.0, sheen: i as f32 / 420.0 };
    println!("compose 1080p (4 strips, median): sheen {:.3} ms, pulse {:.3} ms, colour cross-fade {:.3} ms",
        bench(&art, &sheen), bench(&art, &pulse), bench(&art, &fade));
    println!("compose 4K    (4 strips, median): sheen {:.3} ms, pulse {:.3} ms, colour cross-fade {:.3} ms",
        bench(&art4k, &sheen), bench(&art4k, &pulse), bench(&art4k, &fade));
    let mut v = Vec::new();
    for i in 0..60 {
        let t = Instant::now();
        render::ripple(&mut rbuf, n as i32, 1.25, &[i as f64 / 60.0]);
        v.push(t.elapsed().as_secs_f64() * 1e3);
    }
    println!("arrow sprite render {:.2} ms (per moving frame), ripple frame {:.3} ms", arrow_ms, median(v));
}
