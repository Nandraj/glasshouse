//! `SendInput` backend.

use super::secure;
use crate::input::{Button, Geometry, InputBackend, Toggle};
use std::sync::Mutex;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// Area covered by the capture (set by the capture source), in virtual-screen pixels.
pub static CAPTURE_AREA: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

pub struct WinInput {
    follow_desktop: bool,
}

impl WinInput {
    pub fn new(follow_desktop: bool) -> Self {
        Self { follow_desktop }
    }

    fn attach(&self) {
        if self.follow_desktop {
            let _ = secure::follow();
        }
    }
}

fn send(inputs: &[INPUT]) {
    unsafe {
        let n = SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        if n as usize != inputs.len() {
            tracing::debug!("SendInput injected {n}/{} events (blocked by UIPI/secure desktop?)", inputs.len());
        }
    }
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

fn key(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

impl InputBackend for WinInput {
    fn geometry(&mut self) -> Geometry {
        unsafe {
            let (vx, vy, vw, vh) = (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            );
            let (ox, oy, w, h) = CAPTURE_AREA.lock().unwrap().unwrap_or((vx, vy, vw, vh));
            Geometry { origin_x: ox, origin_y: oy, width: w, height: h, virt_x: vx, virt_y: vy, virt_w: vw, virt_h: vh }
        }
    }

    fn move_abs(&mut self, nx: i32, ny: i32) {
        self.attach();
        send(&[mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, nx, ny, 0)]);
    }

    fn button(&mut self, b: Button, down: bool) {
        self.attach();
        let (flag, data) = match (b, down) {
            (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (Button::X1, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 1),
            (Button::X2, d) => (if d { MOUSEEVENTF_XDOWN } else { MOUSEEVENTF_XUP }, 2),
        };
        send(&[mouse(flag, 0, 0, data)]);
    }

    fn wheel(&mut self, delta: i32, horizontal: bool) {
        self.attach();
        let flag = if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL };
        send(&[mouse(flag, 0, 0, delta as u32)]);
    }

    fn key_scancode(&mut self, code: u8, extended: bool, down: bool) {
        self.attach();
        let mut f = KEYEVENTF_SCANCODE;
        if extended {
            f |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            f |= KEYEVENTF_KEYUP;
        }
        send(&[key(0, code as u16, f)]);
    }

    fn key_unicode(&mut self, unit: u16, down: bool) {
        self.attach();
        let mut f = KEYEVENTF_UNICODE;
        if !down {
            f |= KEYEVENTF_KEYUP;
        }
        send(&[key(0, unit, f)]);
    }

    fn toggle_state(&mut self) -> (bool, bool, bool) {
        unsafe {
            (
                GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0,
                GetKeyState(VK_NUMLOCK.0 as i32) & 1 != 0,
                GetKeyState(VK_SCROLL.0 as i32) & 1 != 0,
            )
        }
    }

    fn tap_toggle(&mut self, which: Toggle) {
        let vk = match which {
            Toggle::Caps => VK_CAPITAL,
            Toggle::Num => VK_NUMLOCK,
            Toggle::Scroll => VK_SCROLL,
        };
        let ext = if which == Toggle::Num { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
        send(&[key(vk.0, 0, ext), key(vk.0, 0, ext | KEYEVENTF_KEYUP)]);
    }
}
