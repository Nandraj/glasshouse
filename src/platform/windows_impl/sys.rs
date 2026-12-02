//! Process-level Windows helpers: DPI awareness, single instance, stop event,
//! firewall rule, local address discovery.

use crate::state::Control;
use anyhow::{Context, Result, bail};
use std::net::IpAddr;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::w;

/// Everything (capture size, mouse coordinates) must be in physical pixels,
/// otherwise display scaling (125%/150%...) would shift the pointer.
pub fn init_process() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

struct MutexGuard(HANDLE);
impl Drop for MutexGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn single_instance() -> Result<Option<Box<dyn std::any::Any>>> {
    unsafe {
        let h = CreateMutexW(None, true, w!("Local\\glasshouse-single-instance")).context("CreateMutexW")?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(h);
            return Ok(None);
        }
        Ok(Some(Box::new(MutexGuard(h))))
    }
}

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

/// `glasshouse stop` signals this named event; a thread in the server turns it into a stop.
pub fn spawn_stop_listener(ctl: Control) {
    let ev = unsafe { CreateEventW(None, true, false, w!("Local\\glasshouse-stop")) };
    let Ok(ev) = ev else { return };
    let ev = SendHandle(ev);
    std::thread::Builder::new()
        .name("glasshouse-stop-listener".into())
        .spawn(move || {
            let ev = ev;
            let mut stop = ctl.subscribe_stop();
            loop {
                let r = unsafe { WaitForSingleObject(ev.0, 500) };
                if r == WAIT_OBJECT_0 {
                    ctl.stop_server();
                    break;
                }
                if *stop.borrow_and_update() {
                    break;
                }
            }
            unsafe {
                let _ = CloseHandle(ev.0);
            }
        })
        .ok();
}

pub fn signal_stop() -> Result<()> {
    unsafe {
        match OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\glasshouse-stop")) {
            Ok(h) => {
                let r = SetEvent(h);
                let _ = CloseHandle(h);
                r.context("SetEvent")?;
                println!("Stop requested.");
                Ok(())
            }
            Err(_) => bail!("glasshouse is not running in this Windows session"),
        }
    }
}

const RULE_NAME: &str = "glasshouse (Private)";

/// Inbound allow rule restricted to the Private profile, the glasshouse executable
/// and (when known) the local bind address. Needs an elevated prompt.
pub fn add_firewall_rule(port: u16, ip: Option<IpAddr>) -> Result<String> {
    let exe = std::env::current_exe()?;
    let mut args = vec![
        "advfirewall".to_string(),
        "firewall".into(),
        "add".into(),
        "rule".into(),
        format!("name={RULE_NAME}"),
        "dir=in".into(),
        "action=allow".into(),
        "protocol=TCP".into(),
        format!("localport={port}"),
        "profile=private".into(),
        format!("program={}", exe.display()),
        "enable=yes".into(),
    ];
    if let Some(ip) = ip {
        args.push(format!("localip={ip}"));
    }
    let out = std::process::Command::new("netsh").args(&args).output().context("running netsh")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(format!("Firewall rule \"{RULE_NAME}\" created (TCP {port}, Private profile only)."))
    } else {
        bail!("netsh failed ({text}). Re-run in an elevated (Administrator) terminal, or run:\n  netsh {}", args.join(" "))
    }
}

pub fn remove_firewall_rule() -> Result<String> {
    let out = std::process::Command::new("netsh")
        .args(["advfirewall", "firewall", "delete", "rule", &format!("name={RULE_NAME}")])
        .output()
        .context("running netsh")?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() { Ok(text) } else { bail!("netsh failed: {text} (run elevated)") }
}

/// Private IPv4 addresses of this machine, via `GetAdaptersAddresses` is overkill:
/// connect-less UDP trick finds the primary one; `ipconfig` output covers the rest.
pub fn local_private_ips() -> Vec<IpAddr> {
    let Ok(out) = std::process::Command::new("ipconfig").output() else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut v = Vec::new();
    for line in text.lines() {
        if line.contains("IPv4") {
            if let Some(ip) = line.rsplit(':').next().and_then(|s| s.trim().parse::<IpAddr>().ok()) {
                if crate::netpolicy::is_private(ip) {
                    v.push(ip);
                }
            }
        }
    }
    v
}
