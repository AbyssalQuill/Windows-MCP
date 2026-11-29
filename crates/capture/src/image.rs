//! Resize (fast_image_resize, SIMD) and encode (PNG fdeflate / JPEG SIMD).

use std::cell::RefCell;

use anyhow::{Result, bail};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

use crate::{Frame, ImageFormat};

thread_local! {
    static RESIZER: RefCell<Resizer> = RefCell::new(Resizer::new());
}

/// Resize a BGRA buffer (alpha treated as an ordinary channel; screen pixels
/// are opaque). `crop` = (left, top, width, height) in source pixels.
pub fn resize(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, crop: Option<(f64, f64, f64, f64)>) -> Result<Vec<u8>> {
    let s = ImageRef::new(sw, sh, src, PixelType::U8x4)?;
    let mut d = Image::new(dw.max(1), dh.max(1), PixelType::U8x4);
    let mut o = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom)).use_alpha(false);
    if let Some((l, t, w, h)) = crop {
        o = o.crop(l, t, w, h);
    }
    RESIZER.with(|r| r.borrow_mut().resize(&s, &mut d, &o))?;
    Ok(d.into_vec())
}

/// `min(scale, max_w/w, max_h/h)` with scale clamped to 0.1..=1 (a max of 0
/// means "no limit").
pub fn fit_scale(w: u32, h: u32, max_w: u32, max_h: u32, scale: f64) -> f64 {
    let mut s = if scale.is_finite() { scale.clamp(0.1, 1.0) } else { 1.0 };
    if max_w > 0 && w > max_w {
        s = s.min(max_w as f64 / w as f64);
    }
    if max_h > 0 && h > max_h {
        s = s.min(max_h as f64 / h as f64);
    }
    s
}

pub fn scaled_size(w: u32, h: u32, s: f64) -> (u32, u32) {
    let f = |v: u32| ((v as f64 * s + 1e-6).floor() as u32).max(1);
    (f(w), f(h))
}

pub fn fit(frame: Frame, max_w: u32, max_h: u32, scale: f64) -> Frame {
    let s = fit_scale(frame.width, frame.height, max_w, max_h, scale);
    let (nw, nh) = scaled_size(frame.width, frame.height, s);
    if s >= 1.0 || (nw, nh) == (frame.width, frame.height) || frame.bgra.is_empty() {
        return frame;
    }
    match resize(&frame.bgra, frame.width, frame.height, nw, nh, None) {
        Ok(bgra) => Frame { width: nw, height: nh, bgra, origin: frame.origin, backend: frame.backend },
        Err(_) => frame,
    }
}

fn bgra_to_rgb(src: &[u8]) -> Vec<u8> {
    let mut rgb = vec![0u8; src.len() / 4 * 3];
    for (d, s) in rgb.as_chunks_mut::<3>().0.iter_mut().zip(src.chunks_exact(4)) {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
    }
    rgb
}

pub fn encode_png(frame: &Frame, filter: png::Filter) -> Result<Vec<u8>> {
    let rgb = bgra_to_rgb(&frame.bgra);
    let mut out = Vec::with_capacity(rgb.len() / 6);
    {
        let mut enc = png::Encoder::new(&mut out, frame.width, frame.height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        enc.set_filter(filter);
        let mut w = enc.write_header()?;
        w.write_image_data(&rgb)?;
        w.finish()?;
    }
    Ok(out)
}

pub fn encode(frame: &Frame, fmt: ImageFormat) -> Result<Vec<u8>> {
    let (w, h) = (frame.width, frame.height);
    if w == 0 || h == 0 || frame.bgra.len() < w as usize * h as usize * 4 {
        bail!("empty or inconsistent frame {w}x{h}");
    }
    match fmt {
        ImageFormat::Png => encode_png(frame, png::Filter::Adaptive),
        ImageFormat::Jpeg(q) => {
            if w > u16::MAX as u32 || h > u16::MAX as u32 {
                bail!("JPEG limited to 65535 px per side");
            }
            let mut out = Vec::with_capacity(w as usize * h as usize / 4);
            let enc = jpeg_encoder::Encoder::new(&mut out, q.clamp(1, 100));
            enc.encode(&frame.bgra, w as u16, h as u16, jpeg_encoder::ColorType::Bgra)?;
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wm_core::Point;
    #[test]
    fn scale_rule() {
        assert_eq!(fit_scale(3840, 2160, 1920, 1080, 1.0), 0.5);
        assert_eq!(scaled_size(3840, 2160, 0.5), (1920, 1080));
        assert_eq!(fit_scale(1920, 1080, 1920, 1080, 1.0), 1.0);
        assert_eq!(fit_scale(1000, 500, 1920, 1080, 5.0), 1.0);
        assert_eq!(fit_scale(1000, 500, 1920, 1080, 0.01), 0.1);
        let s = fit_scale(2560, 1440, 1920, 1080, 1.0);
        assert_eq!(scaled_size(2560, 1440, s), (1920, 1080));
    }
    #[test]
    fn fit_and_encode() {
        let f = Frame { width: 64, height: 32, bgra: vec![200; 64 * 32 * 4], origin: Point::new(5, 6), backend: "t".into() };
        let g = fit(f.clone(), 32, 32, 1.0);
        assert_eq!((g.width, g.height, g.origin), (32, 16, Point::new(5, 6)));
        assert_eq!(g.bgra.len(), 32 * 16 * 4);
        let same = fit(f.clone(), 1920, 1080, 1.0);
        assert_eq!(same.width, 64);
        let png = encode(&f, ImageFormat::Png).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        let jpg = encode(&f, ImageFormat::Jpeg(80)).unwrap();
        assert_eq!(&jpg[0..2], &[0xFF, 0xD8]);
    }
}
