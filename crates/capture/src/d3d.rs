//! Small D3D11 helpers shared by the DDA and WGC backends.

use anyhow::{Context, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::core::Interface;

#[derive(Clone)]
pub struct Device {
    pub dev: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
}

impl Device {
    /// Hardware device on `adapter` (or the default adapter), BGRA support.
    pub fn new(adapter: Option<&IDXGIAdapter>, multithread: bool) -> Result<Self> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_10_0];
        let driver = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
        let (mut dev, mut ctx) = (None, None);
        unsafe {
            D3D11CreateDevice(
                adapter,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .context("D3D11CreateDevice")?;
        }
        let d = Device { dev: dev.context("no device")?, ctx: ctx.context("no context")? };
        if multithread
            && let Ok(mt) = d.ctx.cast::<ID3D11Multithread>() {
                unsafe {
                    let _ = mt.SetMultithreadProtected(true);
                }
            }
        Ok(d)
    }

    pub fn texture(&self, w: u32, h: u32, staging: bool) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w.max(1),
            Height: h.max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
            BindFlags: 0,
            CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
            MiscFlags: 0,
        };
        let mut t = None;
        unsafe { self.dev.CreateTexture2D(&desc, None, Some(&mut t)).context("CreateTexture2D")? };
        t.context("no texture")
    }

    /// Copy `src` box (x, y, w, h in texture pixels) into `dst` at (0,0).
    pub fn copy_region(&self, dst: &ID3D11Texture2D, src: &ID3D11Texture2D, x: u32, y: u32, w: u32, h: u32) {
        let b = D3D11_BOX { left: x, top: y, front: 0, right: x + w, bottom: y + h, back: 1 };
        unsafe { self.ctx.CopySubresourceRegion(dst, 0, 0, 0, 0, src, 0, Some(&b)) };
    }

    /// Map a staging texture and hand rows to `f(row_index, row_bytes)` for the
    /// first `h` rows of width `w` pixels.
    pub fn read(&self, staging: &ID3D11Texture2D, w: u32, h: u32, mut f: impl FnMut(usize, &[u8])) -> Result<()> {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).context("Map staging")? };
        let pitch = m.RowPitch as usize;
        let row = w as usize * 4;
        for y in 0..h as usize {
            let s = unsafe { std::slice::from_raw_parts((m.pData as *const u8).add(y * pitch), row) };
            f(y, s);
        }
        unsafe { self.ctx.Unmap(staging, 0) };
        Ok(())
    }
}

pub fn tex_size(t: &ID3D11Texture2D) -> (u32, u32) {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { t.GetDesc(&mut d) };
    (d.Width, d.Height)
}
