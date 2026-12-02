//! GDI BitBlt capture with software tile diffing. Used when Desktop Duplication is not
//! available (secure desktop, some remote/virtual GPUs).

use crate::display::{Rect, SourcePoll};
use anyhow::{Result, bail};
use std::time::Duration;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

const TILE: usize = 64;

pub struct GdiSource {
    origin: (i32, i32),
    w: usize,
    h: usize,
    screen: HDC,
    mem: HDC,
    bmp: HBITMAP,
    bits: *const u8,
    fb: Vec<u8>,
    first: bool,
}

// The raw pointers are only used from the capture thread that owns the source.
unsafe impl Send for GdiSource {}

impl GdiSource {
    pub fn new() -> Result<Self> {
        unsafe {
            let (x, y, w, h) = (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN) as usize,
                GetSystemMetrics(SM_CYVIRTUALSCREEN) as usize,
            );
            if w == 0 || h == 0 {
                bail!("virtual screen has zero size");
            }
            let screen = GetDC(None);
            if screen.is_invalid() {
                bail!("GetDC failed");
            }
            let mem = CreateCompatibleDC(Some(screen));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            SelectObject(mem, bmp.into());
            super::input::CAPTURE_AREA.lock().unwrap().replace((x, y, w as i32, h as i32));
            Ok(Self { origin: (x, y), w, h, screen, mem, bmp, bits: bits as *const u8, fb: vec![0; w * h * 4], first: true })
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.w as u16, self.h as u16)
    }

    pub fn framebuffer(&self) -> (&[u8], usize) {
        (&self.fb, self.w * 4)
    }

    pub fn poll(&mut self, timeout: Duration) -> Result<SourcePoll> {
        unsafe {
            BitBlt(self.mem, 0, 0, self.w as i32, self.h as i32, Some(self.screen), self.origin.0, self.origin.1, SRCCOPY | CAPTUREBLT)?;
        }
        let cur = unsafe { std::slice::from_raw_parts(self.bits, self.w * self.h * 4) };
        if self.first {
            self.first = false;
            self.fb.copy_from_slice(cur);
            return Ok(SourcePoll::Dirty(vec![Rect { x: 0, y: 0, w: self.w as u16, h: self.h as u16 }]));
        }
        let mut rects = Vec::new();
        for ty in (0..self.h).step_by(TILE) {
            let th = TILE.min(self.h - ty);
            let mut run: Option<usize> = None;
            for tx in (0..self.w).step_by(TILE).chain(Some(self.w)) {
                let changed = tx < self.w && {
                    let tw = TILE.min(self.w - tx);
                    (0..th).any(|r| {
                        let o = ((ty + r) * self.w + tx) * 4;
                        cur[o..o + tw * 4] != self.fb[o..o + tw * 4]
                    })
                };
                match (changed, run) {
                    (true, None) => run = Some(tx),
                    (false, Some(start)) => {
                        let x1 = tx.min(self.w);
                        for r in 0..th {
                            let o = ((ty + r) * self.w + start) * 4;
                            self.fb[o..o + (x1 - start) * 4].copy_from_slice(&cur[o..o + (x1 - start) * 4]);
                        }
                        rects.push(Rect { x: start as u16, y: ty as u16, w: (x1 - start) as u16, h: th as u16 });
                        run = None;
                    }
                    _ => {}
                }
            }
        }
        if rects.is_empty() {
            std::thread::sleep(timeout.min(Duration::from_millis(20)));
            return Ok(SourcePoll::Idle);
        }
        Ok(SourcePoll::Dirty(rects))
    }
}

impl Drop for GdiSource {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.mem);
            ReleaseDC(None, self.screen);
        }
    }
}
