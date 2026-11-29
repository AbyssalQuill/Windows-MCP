//! GDI paths: screen BitBlt fallback and PrintWindow.

use anyhow::{Result, bail};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::PW_RENDERFULLCONTENT;
use wm_core::Rect;
use wm_core::win::hwnd;

use crate::pixels::copy_opaque;

/// 32 bpp top-down DIB selected into a memory DC; freed on drop.
struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: usize,
    h: usize,
}

impl Dib {
    fn new(w: i32, h: i32) -> Result<Self> {
        if w <= 0 || h <= 0 {
            bail!("empty bitmap {w}x{h}");
        }
        unsafe {
            let dc = CreateCompatibleDC(None);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(e.into());
                }
            };
            let old = SelectObject(dc, bmp.into());
            Ok(Dib { dc, bmp, old, bits: bits as *mut u8, w: w as usize, h: h as usize })
        }
    }
    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.w * self.h * 4) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// BitBlt of a virtual-desktop rect from the screen DC (no CAPTUREBLT, so the
/// cursor never flickers). Alpha forced to 255.
pub fn screen(rect: Rect, out: &mut [u8]) -> Result<()> {
    let dib = Dib::new(rect.width(), rect.height())?;
    unsafe {
        let sdc = GetDC(None);
        let r = BitBlt(dib.dc, 0, 0, rect.width(), rect.height(), Some(sdc), rect.left, rect.top, SRCCOPY);
        ReleaseDC(None, sdc);
        r?;
        let _ = GdiFlush();
    }
    let row = dib.w * 4;
    for (d, s) in out.chunks_exact_mut(row).zip(dib.bytes().chunks_exact(row)) {
        copy_opaque(d, s);
    }
    Ok(())
}

/// PrintWindow(PW_RENDERFULLCONTENT) of the whole window rect. Returns raw
/// BGRA (alpha as GDI left it) and the window rect it covers.
pub fn print_window(h: isize) -> Result<(Vec<u8>, Rect)> {
    let wr = wm_core::win::window_rect(h);
    let dib = Dib::new(wr.width(), wr.height())?;
    let ok = unsafe { PrintWindow(hwnd(h), dib.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) };
    unsafe {
        let _ = GdiFlush();
    }
    if !ok.as_bool() {
        bail!("PrintWindow failed");
    }
    Ok((dib.bytes().to_vec(), wr))
}
