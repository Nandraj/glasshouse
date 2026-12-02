//! DXGI Desktop Duplication capture with native dirty rectangles, multi-monitor.
//! Every attached output is duplicated and composed into one virtual-desktop framebuffer.

use crate::display::{Rect, SourcePoll};
use anyhow::{Result, anyhow, bail};
use std::time::Duration;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

struct Output {
    ctx: ID3D11DeviceContext,
    dup: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    /// Output position in virtual-screen coordinates.
    rect: RECT,
}

pub struct DxgiSource {
    outputs: Vec<Output>,
    origin: (i32, i32),
    w: u16,
    h: u16,
    fb: Vec<u8>,
    first: bool,
}

#[derive(Debug)]
pub enum DxgiError {
    /// Duplication lost (mode change, desktop switch): reopen.
    Lost,
    Other(anyhow::Error),
}

impl DxgiSource {
    pub fn new() -> Result<Self> {
        let outputs = open_outputs()?;
        if outputs.is_empty() {
            bail!("no duplicable outputs");
        }
        let (l, t, r, b) = bounds(&outputs);
        let (w, h) = ((r - l) as u16, (b - t) as u16);
        super::input::CAPTURE_AREA.lock().unwrap().replace((l, t, (r - l), (b - t)));
        Ok(Self { outputs, origin: (l, t), w, h, fb: vec![0; w as usize * h as usize * 4], first: true })
    }

    pub fn size(&self) -> (u16, u16) {
        (self.w, self.h)
    }

    pub fn framebuffer(&self) -> (&[u8], usize) {
        (&self.fb, self.w as usize * 4)
    }

    /// Reopen after `Lost`. Returns the new state for the pipeline.
    pub fn reopen(&mut self) -> Result<SourcePoll> {
        let old = (self.w, self.h);
        *self = Self::new()?;
        Ok(if old != (self.w, self.h) {
            SourcePoll::Resized(self.w, self.h)
        } else {
            SourcePoll::Dirty(vec![Rect { x: 0, y: 0, w: self.w, h: self.h }])
        })
    }

    pub fn poll(&mut self, timeout: Duration) -> std::result::Result<SourcePoll, DxgiError> {
        if self.first {
            self.first = false;
            // The first frame is acquired immediately below, but the client needs a full image
            // even if the screen never changes.
            let _ = self.pump(Duration::from_millis(0))?;
            return Ok(SourcePoll::Dirty(vec![Rect { x: 0, y: 0, w: self.w, h: self.h }]));
        }
        let rects = self.pump(timeout)?;
        Ok(if rects.is_empty() { SourcePoll::Idle } else { SourcePoll::Dirty(rects) })
    }

    fn pump(&mut self, timeout: Duration) -> std::result::Result<Vec<Rect>, DxgiError> {
        let n = self.outputs.len().max(1) as u128;
        let ms = ((timeout.as_millis() / n) as u32).max(1);
        let mut dirty = Vec::new();
        let (ox, oy) = self.origin;
        let fbw = self.w as usize;
        for out in &self.outputs {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            let r = unsafe { out.dup.AcquireNextFrame(ms, &mut info, &mut res) };
            match r {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Err(DxgiError::Lost),
                Err(e) => return Err(DxgiError::Other(anyhow!("AcquireNextFrame: {e}"))),
            }
            let result = (|| -> Result<()> {
                // Cursor-only updates carry no new desktop image.
                if info.LastPresentTime == 0 && info.AccumulatedFrames == 0 {
                    return Ok(());
                }
                let res = res.as_ref().ok_or_else(|| anyhow!("no resource"))?;
                let tex: ID3D11Texture2D = res.cast()?;
                let out_w = (out.rect.right - out.rect.left) as u16;
                let out_h = (out.rect.bottom - out.rect.top) as u16;
                let mut rects = frame_rects(&out.dup, &info);
                if rects.is_empty() {
                    rects.push(RECT { left: 0, top: 0, right: out_w as i32, bottom: out_h as i32 });
                }
                unsafe {
                    out.ctx.CopyResource(&out.staging, &tex);
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    out.ctx.Map(&out.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                    let src = mapped.pData as *const u8;
                    let pitch = mapped.RowPitch as usize;
                    for r in rects {
                        let l = r.left.clamp(0, out_w as i32) as usize;
                        let t = r.top.clamp(0, out_h as i32) as usize;
                        let rr = r.right.clamp(0, out_w as i32) as usize;
                        let bb = r.bottom.clamp(0, out_h as i32) as usize;
                        if rr <= l || bb <= t {
                            continue;
                        }
                        let dx = (out.rect.left - ox) as usize + l;
                        let dy = (out.rect.top - oy) as usize + t;
                        let row = (rr - l) * 4;
                        for y in t..bb {
                            let s = std::slice::from_raw_parts(src.add(y * pitch + l * 4), row);
                            let d = ((dy + (y - t)) * fbw + dx) * 4;
                            self.fb_write(d, s);
                        }
                        dirty.push(Rect { x: dx as u16, y: dy as u16, w: (rr - l) as u16, h: (bb - t) as u16 });
                    }
                    out.ctx.Unmap(&out.staging, 0);
                }
                Ok(())
            })();
            unsafe {
                let _ = out.dup.ReleaseFrame();
            }
            if let Err(e) = result {
                return Err(DxgiError::Other(e));
            }
        }
        Ok(dirty)
    }

    fn fb_write(&self, off: usize, data: &[u8]) {
        // SAFETY of aliasing: `pump` borrows `self.outputs` immutably while writing `fb`;
        // the two fields are disjoint, this helper just centralises the bounds check.
        let fb = self.fb.as_ptr() as *mut u8;
        if off + data.len() <= self.fb.len() {
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), fb.add(off), data.len()) };
        }
    }
}

/// Dirty + move-destination rectangles of the acquired frame.
fn frame_rects(dup: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) -> Vec<RECT> {
    let mut out = Vec::new();
    if info.TotalMetadataBufferSize == 0 {
        return out;
    }
    unsafe {
        let mut moves = vec![DXGI_OUTDUPL_MOVE_RECT::default(); (info.TotalMetadataBufferSize as usize) / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1];
        let mut need = 0u32;
        if dup
            .GetFrameMoveRects((moves.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32, moves.as_mut_ptr(), &mut need)
            .is_ok()
        {
            let cnt = need as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
            out.extend(moves.iter().take(cnt).map(|m| m.DestinationRect));
        }
        let mut dirty = vec![RECT::default(); (info.TotalMetadataBufferSize as usize) / std::mem::size_of::<RECT>() + 1];
        let mut need = 0u32;
        match dup.GetFrameDirtyRects((dirty.len() * std::mem::size_of::<RECT>()) as u32, dirty.as_mut_ptr(), &mut need) {
            Ok(()) => out.extend(dirty.iter().take(need as usize / std::mem::size_of::<RECT>())),
            Err(_) => return Vec::new(), // caller falls back to the whole output
        }
    }
    out
}

fn bounds(outs: &[Output]) -> (i32, i32, i32, i32) {
    let l = outs.iter().map(|o| o.rect.left).min().unwrap();
    let t = outs.iter().map(|o| o.rect.top).min().unwrap();
    let r = outs.iter().map(|o| o.rect.right).max().unwrap();
    let b = outs.iter().map(|o| o.rect.bottom).max().unwrap();
    (l, t, r, b)
}

fn open_outputs() -> Result<Vec<Output>> {
    let mut outs = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            ai += 1;
            let mut device: Option<ID3D11Device> = None;
            let mut ctx: Option<ID3D11DeviceContext> = None;
            let base: IDXGIAdapter = adapter.cast()?;
            let mut oi = 0;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                oi += 1;
                let desc = output.GetDesc()?;
                if !desc.AttachedToDesktop.as_bool() {
                    continue;
                }
                if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                    tracing::warn!("output {oi} is rotated; its image will appear rotated");
                }
                if device.is_none() {
                    D3D11CreateDevice(
                        &base,
                        D3D_DRIVER_TYPE_UNKNOWN,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        None,
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut ctx),
                    )?;
                }
                let (dev, c) = (device.clone().unwrap(), ctx.clone().unwrap());
                let out1: IDXGIOutput1 = output.cast()?;
                let dup = out1.DuplicateOutput(&dev)?;
                let rect = desc.DesktopCoordinates;
                let tdesc = D3D11_TEXTURE2D_DESC {
                    Width: (rect.right - rect.left) as u32,
                    Height: (rect.bottom - rect.top) as u32,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                dev.CreateTexture2D(&tdesc, None, Some(&mut staging))?;
                outs.push(Output { ctx: c, dup, staging: staging.unwrap(), rect });
            }
        }
    }
    Ok(outs)
}
