//! Chooses between DXGI and GDI capture and follows desktop switches.

use super::dxgi::{DxgiError, DxgiSource};
use super::gdi::GdiSource;
use super::secure::{self, DesktopKind};
use crate::display::{Rect, ScreenSource, SourcePoll};
use anyhow::Result;
use std::time::Duration;
use tracing::{info, warn};

enum Active {
    Dxgi(DxgiSource),
    Gdi(GdiSource),
}

pub struct AutoSource {
    active: Active,
    follow: bool,
    kind: DesktopKind,
}

// DXGI COM objects are created and used on the single capture thread only.
unsafe impl Send for AutoSource {}

impl AutoSource {
    pub fn new(follow_secure_desktop: bool) -> Result<Self> {
        let kind = if follow_secure_desktop { secure::follow() } else { DesktopKind::User };
        let active = Self::open(&kind)?;
        Ok(Self { active, follow: follow_secure_desktop, kind })
    }

    fn open(kind: &DesktopKind) -> Result<Active> {
        if matches!(kind, DesktopKind::User) {
            match DxgiSource::new() {
                Ok(d) => {
                    info!("capture: DXGI desktop duplication");
                    return Ok(Active::Dxgi(d));
                }
                Err(e) => warn!("DXGI capture unavailable ({e:#}); falling back to GDI"),
            }
        }
        info!("capture: GDI");
        Ok(Active::Gdi(GdiSource::new()?))
    }

    fn full(&self) -> SourcePoll {
        let (w, h) = self.size();
        SourcePoll::Dirty(vec![Rect { x: 0, y: 0, w, h }])
    }
}

impl ScreenSource for AutoSource {
    fn size(&self) -> (u16, u16) {
        match &self.active {
            Active::Dxgi(d) => d.size(),
            Active::Gdi(g) => g.size(),
        }
    }

    fn framebuffer(&self) -> (&[u8], usize) {
        match &self.active {
            Active::Dxgi(d) => d.framebuffer(),
            Active::Gdi(g) => g.framebuffer(),
        }
    }

    fn poll(&mut self, timeout: Duration) -> Result<SourcePoll> {
        if self.follow {
            let kind = secure::follow();
            if kind != self.kind {
                info!(?kind, "input desktop changed");
                let old = self.size();
                self.kind = kind;
                if self.kind == DesktopKind::Unavailable {
                    // Cannot see it (not SYSTEM): freeze on the last frame.
                    std::thread::sleep(timeout);
                    return Ok(SourcePoll::Idle);
                }
                self.active = Self::open(&self.kind)?;
                return Ok(if self.size() != old { let (w, h) = self.size(); SourcePoll::Resized(w, h) } else { self.full() });
            }
            if self.kind == DesktopKind::Unavailable {
                std::thread::sleep(timeout);
                return Ok(SourcePoll::Idle);
            }
        }
        match &mut self.active {
            Active::Gdi(g) => g.poll(timeout),
            Active::Dxgi(d) => match d.poll(timeout) {
                Ok(p) => Ok(p),
                Err(DxgiError::Lost) => {
                    // Mode change / desktop switch / UAC: reopen (picks a new size if needed).
                    std::thread::sleep(Duration::from_millis(100));
                    match d.reopen() {
                        Ok(p) => Ok(p),
                        Err(e) => {
                            warn!("DXGI reopen failed ({e:#}); falling back to GDI");
                            self.active = Active::Gdi(GdiSource::new()?);
                            Ok(self.full())
                        }
                    }
                }
                Err(DxgiError::Other(e)) => {
                    warn!("DXGI error ({e:#}); falling back to GDI");
                    self.active = Active::Gdi(GdiSource::new()?);
                    Ok(self.full())
                }
            },
        }
    }
}
