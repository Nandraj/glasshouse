//! Following the *input desktop* (Winlogon / UAC secure desktop).
//!
//! Only works from a SYSTEM process: a normal user is denied access to the
//! secure desktop, in which case `follow()` reports `Unavailable` and capture simply
//! freezes on the last frame until the user desktop returns.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopKind {
    /// The normal interactive desktop ("Default").
    User,
    /// Winlogon / screen-saver / UAC consent desktop and we may attach to it.
    Secure(String),
    /// Input desktop is not accessible to us.
    Unavailable,
}

const GENERIC_ALL: u32 = 0x1000_0000;

fn desktop_name(h: HDESK) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(h.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// Attach the calling thread to the current input desktop (if permitted) and say what it is.
pub fn follow() -> DesktopKind {
    unsafe {
        let Ok(h) = OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(GENERIC_ALL)) else {
            return DesktopKind::Unavailable;
        };
        let name = desktop_name(h).unwrap_or_default();
        let ok = SetThreadDesktop(h).is_ok();
        // After SetThreadDesktop the handle may be closed; the thread keeps its reference.
        let _ = CloseDesktop(h);
        if !ok {
            return DesktopKind::Unavailable;
        }
        if name.eq_ignore_ascii_case("Default") { DesktopKind::User } else { DesktopKind::Secure(name) }
    }
}
