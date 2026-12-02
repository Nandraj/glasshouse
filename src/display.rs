//! Bridges a platform `ScreenSource` to ironrdp's display traits.
//!
//! The source keeps a fully composed BGRA framebuffer and reports dirty rectangles.
//! The pipeline thread copies only the (accumulated) dirty bounding box into a
//! `BitmapUpdate`, rate limited, with natural back-pressure: if the encoder has
//! not drained the previous update, dirty regions keep accumulating instead of
//! queueing stale frames.

use anyhow::Result;
use bytes::Bytes;
use ironrdp_server::{
    BitmapUpdate, DesktopSize, DisplayUpdate, PixelFormat, RdpServerDisplay, RdpServerDisplayUpdates,
};
use std::num::{NonZeroU16, NonZeroUsize};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn union(self, o: Rect) -> Rect {
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = (self.x + self.w).max(o.x + o.w);
        let y1 = (self.y + self.h).max(o.y + o.h);
        Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 }
    }
    /// Clip to a `w`x`h` surface; `None` if empty.
    pub fn clip(self, w: u16, h: u16) -> Option<Rect> {
        if self.x >= w || self.y >= h || self.w == 0 || self.h == 0 {
            return None;
        }
        Some(Rect { x: self.x, y: self.y, w: self.w.min(w - self.x), h: self.h.min(h - self.y) })
    }
}

pub enum SourcePoll {
    /// Nothing changed within the timeout.
    Idle,
    /// Desktop size changed; the framebuffer was reallocated and is entirely dirty.
    Resized(u16, u16),
    /// These regions changed (already merged into the framebuffer).
    Dirty(Vec<Rect>),
}

pub trait ScreenSource: Send + 'static {
    fn size(&self) -> (u16, u16);
    fn poll(&mut self, timeout: Duration) -> Result<SourcePoll>;
    /// Tightly packed? No: returns `(bytes, stride)` of the full BGRA framebuffer.
    fn framebuffer(&self) -> (&[u8], usize);
}

/// RDP wants widths that are a multiple of 4 for the bitmap codecs.
pub fn align_size(w: u16, h: u16) -> (u16, u16) {
    ((w & !3).max(4), (h & !1).max(2))
}

/// Factory creating a fresh source for every client connection.
pub type SourceFactory = Box<dyn Fn() -> Result<Box<dyn ScreenSource>> + Send>;

pub struct ScreenDisplay {
    factory: SourceFactory,
    max_fps: u32,
    /// Size reported to the client; a probe source is created to measure it.
    size: Option<(u16, u16)>,
}

impl ScreenDisplay {
    pub fn new(factory: SourceFactory, max_fps: u32) -> Self {
        Self { factory, max_fps: max_fps.clamp(1, 120), size: None }
    }
}

struct Updates {
    rx: mpsc::Receiver<DisplayUpdate>,
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> Result<Option<DisplayUpdate>> {
        Ok(self.rx.recv().await)
    }
}

#[async_trait::async_trait]
impl RdpServerDisplay for ScreenDisplay {
    async fn size(&mut self) -> DesktopSize {
        if self.size.is_none() {
            match (self.factory)() {
                Ok(s) => {
                    let (w, h) = s.size();
                    self.size = Some(align_size(w, h));
                }
                Err(e) => {
                    warn!("cannot probe screen size: {e:#}");
                    self.size = Some((1280, 720));
                }
            }
        }
        let (width, height) = self.size.unwrap();
        DesktopSize { width, height }
    }

    async fn updates(&mut self) -> Result<Box<dyn RdpServerDisplayUpdates>> {
        let src = (self.factory)()?;
        let (tx, rx) = mpsc::channel(1);
        let fps = self.max_fps;
        std::thread::Builder::new().name("glasshouse-capture".into()).spawn(move || {
            if let Err(e) = pump(src, tx, fps) {
                warn!("capture stopped: {e:#}");
            }
        })?;
        Ok(Box::new(Updates { rx }))
    }
}

fn pump(mut src: Box<dyn ScreenSource>, tx: mpsc::Sender<DisplayUpdate>, fps: u32) -> Result<()> {
    let interval = Duration::from_micros(1_000_000 / fps as u64);
    let (mut w, mut h) = align_size(src.size().0, src.size().1);
    let mut acc: Option<Rect> = Some(Rect { x: 0, y: 0, w, h });
    let mut last_send = Instant::now() - interval;
    // Debug statistics: `RUST_LOG=glasshouse=debug`
    let (mut stat_t, mut frames, mut pixels, mut busy) = (Instant::now(), 0u32, 0u64, 0u32);
    loop {
        if stat_t.elapsed() >= Duration::from_secs(5) {
            debug!(
                fps = frames as f32 / stat_t.elapsed().as_secs_f32(),
                avg_kpixels = if frames > 0 { pixels / frames as u64 / 1000 } else { 0 },
                encoder_busy_skips = busy,
                "capture stats"
            );
            (stat_t, frames, pixels, busy) = (Instant::now(), 0, 0, 0);
        }
        if tx.is_closed() {
            debug!("display channel closed; capture thread exiting");
            return Ok(());
        }
        match src.poll(Duration::from_millis(50))? {
            SourcePoll::Idle => {}
            SourcePoll::Resized(nw, nh) => {
                let (nw, nh) = align_size(nw, nh);
                if (nw, nh) != (w, h) {
                    (w, h) = (nw, nh);
                    if tx.blocking_send(DisplayUpdate::Resize(DesktopSize { width: w, height: h })).is_err() {
                        return Ok(());
                    }
                }
                acc = Some(Rect { x: 0, y: 0, w, h });
            }
            SourcePoll::Dirty(rects) => {
                for r in rects.into_iter().filter_map(|r| r.clip(w, h)) {
                    acc = Some(acc.map_or(r, |a| a.union(r)));
                }
            }
        }
        let Some(region) = acc else { continue };
        let since = last_send.elapsed();
        if since < interval {
            std::thread::sleep(interval - since);
        }
        if tx.capacity() == 0 {
            busy += 1;
            continue; // encoder busy: keep accumulating
        }
        let (fb, stride) = src.framebuffer();
        let Some(update) = extract(fb, stride, region) else {
            acc = None;
            continue;
        };
        let area = update.width.get() as u64 * update.height.get() as u64;
        if tx.try_send(DisplayUpdate::Bitmap(update)).is_ok() {
            frames += 1;
            pixels += area;
            acc = None;
            last_send = Instant::now();
        }
    }
}

fn extract(fb: &[u8], stride: usize, r: Rect) -> Option<BitmapUpdate> {
    let (w, h) = (NonZeroU16::new(r.w)?, NonZeroU16::new(r.h)?);
    let row = r.w as usize * 4;
    let mut data = Vec::with_capacity(row * r.h as usize);
    for y in 0..r.h as usize {
        let start = (r.y as usize + y) * stride + r.x as usize * 4;
        data.extend_from_slice(fb.get(start..start + row)?);
    }
    Some(BitmapUpdate {
        x: r.x,
        y: r.y,
        width: w,
        height: h,
        format: PixelFormat::BgrA32,
        data: Bytes::from(data),
        stride: NonZeroUsize::new(row)?,
    })
}

// ---------------------------------------------------------------------------
// Test pattern source (milestone 1; also the non-Windows development backend)
// ---------------------------------------------------------------------------

pub struct PatternSource {
    w: u16,
    h: u16,
    fb: Vec<u8>,
    tick: u32,
    animate: bool,
    sent_first: bool,
}

impl PatternSource {
    pub fn new(w: u16, h: u16, animate: bool) -> Self {
        let (w, h) = align_size(w, h);
        let mut s = Self { w, h, fb: vec![0; w as usize * h as usize * 4], tick: 0, animate, sent_first: false };
        s.paint_static();
        s
    }

    fn put(&mut self, x: usize, y: usize, b: u8, g: u8, r: u8) {
        let i = (y * self.w as usize + x) * 4;
        self.fb[i..i + 4].copy_from_slice(&[b, g, r, 255]);
    }

    /// SMPTE-like colour bars with a gradient strip and a 1px border (to spot cropping).
    fn paint_static(&mut self) {
        let bars: [(u8, u8, u8); 7] =
            [(255, 255, 255), (255, 255, 0), (0, 255, 255), (0, 255, 0), (255, 0, 255), (255, 0, 0), (0, 0, 255)];
        let (w, h) = (self.w as usize, self.h as usize);
        for y in 0..h {
            for x in 0..w {
                let (r, g, b) = if y < h * 3 / 4 {
                    bars[x * 7 / w]
                } else {
                    let v = (x * 255 / w) as u8;
                    (v, v, v)
                };
                let edge = x == 0 || y == 0 || x == w - 1 || y == h - 1;
                if edge { self.put(x, y, 0, 0, 0) } else { self.put(x, y, b, g, r) }
            }
        }
    }
}

impl ScreenSource for PatternSource {
    fn size(&self) -> (u16, u16) {
        (self.w, self.h)
    }
    fn poll(&mut self, timeout: Duration) -> Result<SourcePoll> {
        if !self.sent_first {
            self.sent_first = true;
            return Ok(SourcePoll::Dirty(vec![Rect { x: 0, y: 0, w: self.w, h: self.h }]));
        }
        std::thread::sleep(timeout);
        if !self.animate {
            return Ok(SourcePoll::Idle);
        }
        // Moving 64x64 square: proves partial updates work.
        self.tick = self.tick.wrapping_add(8);
        let sz = 64usize.min(self.w as usize / 2).min(self.h as usize / 2);
        let x = (self.tick as usize) % (self.w as usize - sz);
        let y = self.h as usize / 3;
        let old = Rect { x: x.saturating_sub(8) as u16, y: y as u16, w: (sz + 8) as u16, h: sz as u16 };
        for yy in y..y + sz {
            for xx in x.saturating_sub(8)..x + sz {
                if xx >= x { self.put(xx, yy, 40, 40, 40) } else { self.put(xx, yy, 128, 128, 128) }
            }
        }
        Ok(SourcePoll::Dirty(vec![old]))
    }
    fn framebuffer(&self) -> (&[u8], usize) {
        (&self.fb, self.w as usize * 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_union_and_clip() {
        let a = Rect { x: 10, y: 10, w: 10, h: 10 };
        let b = Rect { x: 30, y: 5, w: 5, h: 5 };
        assert_eq!(a.union(b), Rect { x: 10, y: 5, w: 25, h: 15 });
        assert_eq!(a.clip(15, 100), Some(Rect { x: 10, y: 10, w: 5, h: 10 }));
        assert_eq!(a.clip(10, 100), None);
    }

    #[test]
    fn extract_copies_only_region() {
        let mut s = PatternSource::new(64, 32, false);
        s.fb.iter_mut().for_each(|b| *b = 0);
        s.put(5, 3, 1, 2, 3);
        let (fb, stride) = s.framebuffer();
        let u = extract(fb, stride, Rect { x: 4, y: 3, w: 4, h: 2 }).unwrap();
        assert_eq!(u.width.get(), 4);
        assert_eq!(&u.data[4..8], &[1, 2, 3, 255]);
        assert_eq!(u.stride.get(), 16);
    }

    #[test]
    fn alignment() {
        assert_eq!(align_size(1366, 768), (1364, 768));
        assert_eq!(align_size(1, 1), (4, 2));
    }
}
