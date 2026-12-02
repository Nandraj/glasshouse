#![allow(unsafe_op_in_unsafe_fn)]
//! Notification-area icon: state colour, balloon notifications, and a menu with
//! "Disconnect" and "Stop server". The icon is always present while the server runs.

use crate::state::{Control, UiEvent, UiSink};
use anyhow::{Result, bail};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const WM_TRAY: u32 = WM_APP + 1;
const WM_STATE: u32 = WM_APP + 2;
const WM_EXIT: u32 = WM_APP + 3;
const ID_DISCONNECT: usize = 1001;
const ID_STOP: usize = 1002;

#[derive(Clone, Copy, PartialEq)]
enum Level {
    Info,
    Warn,
    Error,
}

struct Shared {
    ctl: Option<Control>,
    connected: bool,
    status: String,
    notice: Option<(String, String, Level)>,
}

static SHARED: Mutex<Shared> =
    Mutex::new(Shared { ctl: None, connected: false, status: String::new(), notice: None });
static HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn hwnd() -> HWND {
    HWND(HWND_RAW.load(Ordering::SeqCst) as *mut _)
}

pub struct Tray {
    idle: HICON,
    live: HICON,
}

struct Sink;
impl UiSink for Sink {
    fn event(&self, ev: UiEvent) {
        tracing::info!(?ev, "ui");
        let mut s = SHARED.lock().unwrap();
        match ev {
            UiEvent::Listening(a) => s.status = format!("glasshouse: listening on {a}"),
            UiEvent::Connected(a) => {
                s.connected = true;
                s.status = format!("glasshouse: {a} is connected");
                s.notice = Some((
                    "Remote desktop connected".into(),
                    format!("{a} is now viewing and controlling this PC. Use the tray menu to disconnect."),
                    Level::Warn,
                ));
            }
            UiEvent::Disconnected => {
                s.connected = false;
                s.status = "glasshouse: no client connected".into();
                s.notice = Some(("Remote desktop disconnected".into(), "The client has disconnected.".into(), Level::Info));
            }
            UiEvent::AuthFailed(a) => {
                s.notice = Some(("Failed login".into(), format!("Wrong credentials from {a}."), Level::Warn));
            }
            UiEvent::LockedOut(d) => {
                s.notice = Some((
                    "Logins locked".into(),
                    format!("Too many failed attempts. Locked for {} s.", d.as_secs()),
                    Level::Error,
                ));
            }
            UiEvent::Rejected(a) => {
                s.notice = Some(("Connection blocked".into(), format!("{a} is not on a private network."), Level::Warn));
            }
            UiEvent::Info(m) => s.notice = Some(("glasshouse".into(), m, Level::Info)),
        }
        drop(s);
        unsafe {
            let _ = PostMessageW(Some(hwnd()), WM_STATE, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn request_exit() {
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_EXIT, WPARAM(0), LPARAM(0));
    }
}

fn make_icon(rgb: (u8, u8, u8)) -> Result<HICON> {
    const N: usize = 32;
    let xor = crate::logo::render_bgra(N, rgb);
    let and = vec![0u8; N * N / 8];
    unsafe {
        let inst = GetModuleHandleW(None)?;
        Ok(CreateIcon(Some(inst.into()), N as i32, N as i32, 1, 32, and.as_ptr(), xor.as_ptr())?)
    }
}

fn fill<const L: usize>(dst: &mut [u16; L], s: &str) {
    let mut i = 0;
    for u in s.encode_utf16().take(L - 1) {
        dst[i] = u;
        i += 1;
    }
    dst[i] = 0;
}

impl Tray {
    pub fn create(ctl: Control) -> Result<Self> {
        SHARED.lock().unwrap().ctl = Some(ctl);
        SHARED.lock().unwrap().status = "glasshouse: starting".into();
        let tray = Tray { idle: make_icon((15, 118, 110))?, live: make_icon((200, 40, 40))? };
        unsafe {
            let inst = GetModuleHandleW(None)?;
            let class = w!("glasshouse_tray_window");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                bail!("RegisterClassW failed");
            }
            let h = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("glasshouse"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(inst.into()),
                None,
            )?;
            HWND_RAW.store(h.0 as isize, Ordering::SeqCst);
            TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::SeqCst);
            let _ = ICONS.set((tray.idle.0 as isize, tray.live.0 as isize));
            if !notify(NIM_ADD, false, None) {
                bail!("Shell_NotifyIconW(NIM_ADD) failed");
            }
        }
        Ok(tray)
    }

    pub fn sink(&self) -> Arc<dyn UiSink> {
        Arc::new(Sink)
    }

    pub fn run_message_loop(&self) {
        unsafe {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            notify(NIM_DELETE, false, None);
        }
    }
}

static ICONS: std::sync::OnceLock<(isize, isize)> = std::sync::OnceLock::new();

/// Add/modify the icon. `balloon`: also show the pending notification.
unsafe fn notify(cmd: NOTIFY_CMD, balloon: bool, notice: Option<(String, String, Level)>) -> bool {
    let s = SHARED.lock().unwrap();
    let (idle, live) = ICONS.get().copied().unwrap_or((0, 0));
    let icon = HICON(if s.connected { live } else { idle } as *mut _);
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd(),
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    fill(&mut nid.szTip, &s.status);
    if balloon {
        if let Some((title, text, lvl)) = notice {
            nid.uFlags |= NIF_INFO;
            fill(&mut nid.szInfoTitle, &title);
            fill(&mut nid.szInfo, &text);
            nid.dwInfoFlags = match lvl {
                Level::Info => NIIF_INFO,
                Level::Warn => NIIF_WARNING,
                Level::Error => NIIF_ERROR,
            };
        }
    }
    Shell_NotifyIconW(cmd, &nid).as_bool()
}

use windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE as NOTIFY_CMD;

unsafe fn show_menu(h: HWND) {
    let (connected, status, ctl) = {
        let s = SHARED.lock().unwrap();
        (s.connected, s.status.clone(), s.ctl.clone())
    };
    let Ok(menu) = CreatePopupMenu() else { return };
    let status_w: Vec<u16> = status.encode_utf16().chain(Some(0)).collect();
    let _ = AppendMenuW(menu, MF_STRING | MF_DISABLED, 0, PCWSTR(status_w.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let flags = if connected { MF_STRING } else { MF_STRING | MF_GRAYED };
    let _ = AppendMenuW(menu, flags, ID_DISCONNECT, w!("Disconnect client"));
    let _ = AppendMenuW(menu, MF_STRING, ID_STOP, w!("Stop server"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(h);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, Some(0), h, None);
    let _ = DestroyMenu(menu);
    if let Some(ctl) = ctl {
        match cmd.0 as usize {
            ID_DISCONNECT => ctl.disconnect_client(),
            ID_STOP => ctl.stop_server(),
            _ => {}
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_STATE => {
            let notice = SHARED.lock().unwrap().notice.take();
            let has = notice.is_some();
            notify(NIM_MODIFY, has, notice);
            LRESULT(0)
        }
        WM_TRAY => {
            let ev = (lp.0 & 0xffff) as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP || ev == WM_CONTEXTMENU {
                show_menu(h);
            }
            LRESULT(0)
        }
        WM_EXIT => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if m == TASKBAR_CREATED.load(Ordering::SeqCst) && m != 0 => {
            notify(NIM_ADD, false, None); // explorer restarted: re-add the icon
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}
