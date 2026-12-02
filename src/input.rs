//! Platform independent input logic: coordinate mapping, pressed-key tracking and
//! "release everything" on disconnect. The OS specific part is the `InputBackend`.

use ironrdp_pdu::input::fast_path::SynchronizeFlags;
use ironrdp_server::{KeyboardEvent, MouseEvent, RdpServerInputHandler};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// The captured desktop in *physical* pixels, in virtual-screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Top-left of the area we capture (virtual desktop origin).
    pub origin_x: i32,
    pub origin_y: i32,
    /// Size we advertised to the client.
    pub width: i32,
    pub height: i32,
    /// Whole virtual screen (all monitors), used to normalise SendInput coordinates.
    pub virt_x: i32,
    pub virt_y: i32,
    pub virt_w: i32,
    pub virt_h: i32,
}

/// Normalise a physical coordinate to the 0..=65535 range used by
/// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`. Rounds to nearest so the
/// pointer lands on exactly the requested pixel under any DPI scaling.
pub fn normalize(px: i32, origin: i32, extent: i32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let rel = (px - origin).clamp(0, extent - 1) as i64;
    ((rel * 65535 + (extent as i64 - 1) / 2) / (extent as i64 - 1)) as i32
}

impl Geometry {
    /// Map RDP framebuffer coordinates to normalised SendInput coordinates.
    pub fn to_abs(&self, x: u16, y: u16) -> (i32, i32) {
        let x = (x as i32).min(self.width - 1).max(0);
        let y = (y as i32).min(self.height - 1).max(0);
        (
            normalize(self.origin_x + x, self.virt_x, self.virt_w),
            normalize(self.origin_y + y, self.virt_y, self.virt_h),
        )
    }
}

pub trait InputBackend: Send {
    fn geometry(&mut self) -> Geometry;
    /// Absolute move, normalised 0..=65535 over the virtual desktop.
    fn move_abs(&mut self, nx: i32, ny: i32);
    fn button(&mut self, b: Button, down: bool);
    /// `delta` in wheel units (120 = one notch).
    fn wheel(&mut self, delta: i32, horizontal: bool);
    fn key_scancode(&mut self, code: u8, extended: bool, down: bool);
    fn key_unicode(&mut self, unit: u16, down: bool);
    /// (caps, num, scroll)
    fn toggle_state(&mut self) -> (bool, bool, bool);
    fn tap_toggle(&mut self, which: Toggle);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    Caps,
    Num,
    Scroll,
}

pub struct InputHandler<B: InputBackend> {
    backend: B,
    keys: BTreeSet<(u8, bool)>,
    unicode: BTreeSet<u16>,
    buttons: BTreeSet<Button>,
}

impl<B: InputBackend> InputHandler<B> {
    pub fn new(backend: B) -> Self {
        Self { backend, keys: BTreeSet::new(), unicode: BTreeSet::new(), buttons: BTreeSet::new() }
    }

    pub fn keyboard(&mut self, ev: KeyboardEvent) {
        match ev {
            KeyboardEvent::Pressed { code, extended } => {
                self.keys.insert((code, extended));
                self.backend.key_scancode(code, extended, true);
            }
            KeyboardEvent::Released { code, extended } => {
                // Release even if we never saw the press: harmless and avoids stuck state.
                self.keys.remove(&(code, extended));
                self.backend.key_scancode(code, extended, false);
            }
            KeyboardEvent::UnicodePressed(u) => {
                self.unicode.insert(u);
                self.backend.key_unicode(u, true);
            }
            KeyboardEvent::UnicodeReleased(u) => {
                self.unicode.remove(&u);
                self.backend.key_unicode(u, false);
            }
            KeyboardEvent::Synchronize(f) => self.sync_toggles(f),
        }
    }

    fn sync_toggles(&mut self, f: SynchronizeFlags) {
        let (caps, num, scroll) = self.backend.toggle_state();
        if caps != f.contains(SynchronizeFlags::CAPS_LOCK) {
            self.backend.tap_toggle(Toggle::Caps);
        }
        if num != f.contains(SynchronizeFlags::NUM_LOCK) {
            self.backend.tap_toggle(Toggle::Num);
        }
        if scroll != f.contains(SynchronizeFlags::SCROLL_LOCK) {
            self.backend.tap_toggle(Toggle::Scroll);
        }
    }

    pub fn mouse(&mut self, ev: MouseEvent) {
        use MouseEvent::*;
        match ev {
            Move { x, y } => {
                let g = self.backend.geometry();
                let (nx, ny) = g.to_abs(x, y);
                self.backend.move_abs(nx, ny);
            }
            LeftPressed => self.btn(Button::Left, true),
            LeftReleased => self.btn(Button::Left, false),
            RightPressed => self.btn(Button::Right, true),
            RightReleased => self.btn(Button::Right, false),
            MiddlePressed => self.btn(Button::Middle, true),
            MiddleReleased => self.btn(Button::Middle, false),
            Button4Pressed => self.btn(Button::X1, true),
            Button4Released => self.btn(Button::X1, false),
            Button5Pressed => self.btn(Button::X2, true),
            Button5Released => self.btn(Button::X2, false),
            VerticalScroll { value } => self.backend.wheel(value as i32, false),
            Scroll { x, y } => {
                if y != 0 {
                    self.backend.wheel(y, false);
                }
                if x != 0 {
                    self.backend.wheel(x, true);
                }
            }
            RelMove { .. } => {} // we advertise absolute pointing only
        }
    }

    fn btn(&mut self, b: Button, down: bool) {
        if down {
            self.buttons.insert(b);
        } else {
            self.buttons.remove(&b);
        }
        self.backend.button(b, down);
    }

    /// Release every key and mouse button we believe is held. Called on disconnect.
    pub fn release_all(&mut self) {
        for (code, ext) in std::mem::take(&mut self.keys) {
            self.backend.key_scancode(code, ext, false);
        }
        for u in std::mem::take(&mut self.unicode) {
            self.backend.key_unicode(u, false);
        }
        for b in std::mem::take(&mut self.buttons) {
            self.backend.button(b, false);
        }
    }

    pub fn held(&self) -> usize {
        self.keys.len() + self.unicode.len() + self.buttons.len()
    }
}

/// Handle given to ironrdp (one per connection); the server loop keeps another clone
/// to release stuck input when the connection ends.
pub struct SharedInput<B: InputBackend>(pub Arc<Mutex<InputHandler<B>>>);

impl<B: InputBackend> Clone for SharedInput<B> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<B: InputBackend + 'static> RdpServerInputHandler for SharedInput<B> {
    fn keyboard(&mut self, event: KeyboardEvent) {
        self.0.lock().unwrap().keyboard(event);
    }
    fn mouse(&mut self, event: MouseEvent) {
        self.0.lock().unwrap().mouse(event);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[derive(Default)]
    pub struct Mock {
        pub log: Vec<String>,
        pub geo: Option<Geometry>,
        pub toggles: (bool, bool, bool),
    }
    impl InputBackend for Mock {
        fn geometry(&mut self) -> Geometry {
            self.geo.unwrap()
        }
        fn move_abs(&mut self, nx: i32, ny: i32) {
            self.log.push(format!("move {nx},{ny}"));
        }
        fn button(&mut self, b: Button, down: bool) {
            self.log.push(format!("btn {b:?} {down}"));
        }
        fn wheel(&mut self, d: i32, h: bool) {
            self.log.push(format!("wheel {d} {h}"));
        }
        fn key_scancode(&mut self, c: u8, e: bool, d: bool) {
            self.log.push(format!("key {c:#x} {e} {d}"));
        }
        fn key_unicode(&mut self, u: u16, d: bool) {
            self.log.push(format!("uni {u:#x} {d}"));
        }
        fn toggle_state(&mut self) -> (bool, bool, bool) {
            self.toggles
        }
        fn tap_toggle(&mut self, w: Toggle) {
            self.log.push(format!("tap {w:?}"));
        }
    }

    fn geo(w: i32, h: i32) -> Geometry {
        Geometry { origin_x: 0, origin_y: 0, width: w, height: h, virt_x: 0, virt_y: 0, virt_w: w, virt_h: h }
    }

    #[test]
    fn normalize_hits_corners_and_center() {
        assert_eq!(normalize(0, 0, 1920), 0);
        assert_eq!(normalize(1919, 0, 1920), 65535);
        let mid = normalize(960, 0, 1920);
        assert!((mid - 32768).abs() <= 20, "{mid}");
    }

    /// Windows converts normalised back with `n * extent / 65536`; the round trip must be exact
    /// for every pixel at common sizes, including a 150% scaled laptop panel (2880x1800 physical).
    #[test]
    fn roundtrip_exact_for_every_pixel() {
        for ext in [1280, 1920, 2560, 2880, 3840] {
            for px in 0..ext {
                let n = normalize(px, 0, ext) as i64;
                let back = (n * ext as i64 + 32767) / 65536; // windows rounding
                let back2 = n * ext as i64 / 65536;
                assert!(back == px as i64 || back2 == px as i64, "ext {ext} px {px} -> {n} -> {back}/{back2}");
            }
        }
    }

    #[test]
    fn multi_monitor_negative_origin() {
        // Left monitor at x=-1920, primary at 0; captured area == virtual screen.
        let g = Geometry { origin_x: -1920, origin_y: 0, width: 3840, height: 1080, virt_x: -1920, virt_y: 0, virt_w: 3840, virt_h: 1080 };
        assert_eq!(g.to_abs(0, 0), (0, 0));
        assert_eq!(g.to_abs(3839, 1079), (65535, 65535));
    }

    #[test]
    fn out_of_range_clamped() {
        let g = geo(100, 100);
        assert_eq!(g.to_abs(5000, 5000), (65535, 65535));
    }

    #[test]
    fn release_all_releases_stuck_input() {
        let mut h = InputHandler::new(Mock { geo: Some(geo(100, 100)), ..Default::default() });
        h.keyboard(KeyboardEvent::Pressed { code: 0x1d, extended: false }); // ctrl
        h.keyboard(KeyboardEvent::Pressed { code: 0x1e, extended: false }); // a
        h.keyboard(KeyboardEvent::Pressed { code: 0x4b, extended: true }); // left arrow
        h.keyboard(KeyboardEvent::UnicodePressed(0x20ac));
        h.mouse(MouseEvent::LeftPressed);
        h.keyboard(KeyboardEvent::Released { code: 0x1e, extended: false });
        assert_eq!(h.held(), 4);
        h.backend.log.clear();
        h.release_all();
        assert_eq!(h.held(), 0);
        let log = h.backend.log.join("|");
        assert!(log.contains("key 0x1d false false"));
        assert!(log.contains("key 0x4b true false"));
        assert!(log.contains("uni 0x20ac false"));
        assert!(log.contains("btn Left false"));
        assert!(!log.contains("0x1e"));
    }

    #[test]
    fn caps_sync_only_taps_when_different() {
        let mut h = InputHandler::new(Mock { geo: Some(geo(10, 10)), toggles: (false, true, false), ..Default::default() });
        h.keyboard(KeyboardEvent::Synchronize(SynchronizeFlags::CAPS_LOCK | SynchronizeFlags::NUM_LOCK));
        assert_eq!(h.backend.log, vec!["tap Caps"]);
    }
}
