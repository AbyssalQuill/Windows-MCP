//! Pixel loops on BGRA8 rows (auto-vectorised by LLVM).

/// Copy a row and force alpha to 255 (screen pixels are opaque).
#[inline]
pub fn copy_opaque(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.chunks_exact(4)) {
        let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]) | 0xFF00_0000;
        d.copy_from_slice(&v.to_le_bytes());
    }
}

/// Premultiplied "src over dst" for one row (dst opaque stays opaque).
#[inline]
pub fn blend_over(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.chunks_exact(4)) {
        let a = s[3] as u32;
        if a == 255 {
            d.copy_from_slice(s);
        } else if a != 0 {
            let ia = 255 - a;
            for c in 0..3 {
                let v = s[c] as u32 + (d[c] as u32 * ia + 127) / 255;
                d[c] = v.min(255) as u8;
            }
            d[3] = (a + (d[3] as u32 * ia + 127) / 255).min(255) as u8;
        }
    }
}

/// Fill a BGRA row with one colour.
#[inline]
pub fn fill(dst: &mut [u8], bgra: [u8; 4]) {
    for d in dst.as_chunks_mut::<4>().0 {
        d.copy_from_slice(&bgra);
    }
}

/// True when every alpha byte is zero (PrintWindow/GDI leave alpha undefined).
pub fn alpha_all_zero(buf: &[u8]) -> bool {
    buf.as_chunks::<4>().0.iter().all(|p| p[3] == 0)
}

pub fn force_opaque(buf: &mut [u8]) {
    for p in buf.as_chunks_mut::<4>().0 {
        p[3] = 255;
    }
}

/// Clear the four Win11 rounded corners (radius `r`) of a premultiplied
/// w x h image to transparent, with a 1 px anti-aliased edge.
pub fn round_corners(buf: &mut [u8], w: usize, h: usize, r: usize) {
    if r == 0 || w < 2 * r || h < 2 * r {
        return;
    }
    let rf = r as f32;
    for y in 0..r {
        for x in 0..r {
            // distance of the pixel centre to the corner circle centre
            let dx = rf - (x as f32 + 0.5);
            let dy = rf - (y as f32 + 0.5);
            let cov = (rf - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
            if cov >= 1.0 {
                continue;
            }
            for (cx, cy) in [(x, y), (w - 1 - x, y), (x, h - 1 - y), (w - 1 - x, h - 1 - y)] {
                let i = (cy * w + cx) * 4;
                for c in 0..4 {
                    buf[i + c] = (buf[i + c] as f32 * cov + 0.5) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn blend() {
        let mut d = [10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255];
        let s = [200, 100, 50, 255, 0, 0, 0, 0, 64, 64, 64, 128];
        blend_over(&mut d, &s);
        assert_eq!(&d[0..4], &[200, 100, 50, 255]);
        assert_eq!(&d[4..8], &[10, 20, 30, 255]);
        assert_eq!(&d[8..12], &[69, 74, 79, 255]);
    }
    #[test]
    fn corners() {
        let (w, h) = (20, 20);
        let mut b = vec![255u8; w * h * 4];
        round_corners(&mut b, w, h, 8);
        assert_eq!(b[3], 0); // (0,0) transparent
        assert_eq!(b[((h - 1) * w + w - 1) * 4 + 3], 0);
        assert_eq!(b[(10 * w + 10) * 4 + 3], 255);
        let mut o = vec![0u8; 8];
        copy_opaque(&mut o, &[1, 2, 3, 0, 4, 5, 6, 7]);
        assert_eq!(o, [1, 2, 3, 255, 4, 5, 6, 255]);
    }
}
