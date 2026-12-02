#![allow(unsafe_op_in_unsafe_fn)]
//! Optional Windows service ("glasshouse-secure-desktop") that makes the lock screen and UAC
//! prompts reachable.
//!
//! * Install is explicit and the start type is MANUAL: `sc start glasshouse`/`net start glasshouse`.
//!   Nothing starts at boot.
//! * The service itself does no RDP. It launches `glasshouse start` in the active console
//!   session with a SYSTEM token, on a visible console window and with the normal tray icon,
//!   so the "no hidden mode" rule still holds. SYSTEM is what allows attaching to the
//!   Winlogon desktop.

use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::net::IpAddr;
use std::sync::mpsc;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary, TokenSessionId,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcess, GetExitCodeProcess,
    OpenProcessToken, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};
use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode, ServiceInfo,
    ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_dispatcher;
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::define_windows_service;

const NAME: &str = "glasshouse";

pub fn install(ip: IpAddr, port: u16) -> Result<String> {
    let cfgdir = crate::config::data_dir()?;
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .context("opening the service manager (run from an elevated prompt)")?;
    let info = ServiceInfo {
        name: OsString::from(NAME),
        display_name: OsString::from("glasshouse remote desktop (lock screen / UAC support)"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::OnDemand, // manual: never auto-starts
        error_control: ServiceErrorControl::Normal,
        executable_path: std::env::current_exe()?,
        launch_arguments: vec![
            "service-run".into(),
            "--ip".into(),
            ip.to_string().into(),
            "--port".into(),
            port.to_string().into(),
            "--config-dir".into(),
            cfgdir.into_os_string(),
        ],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let svc = mgr.create_service(&info, ServiceAccess::CHANGE_CONFIG)?;
    svc.set_description("Starts glasshouse in the active console session as SYSTEM so the lock screen and UAC prompts can be shared. Manual start only.")?;
    Ok(format!("Service \"{NAME}\" installed (manual start). Start it with:  net start {NAME}\nStop it with:  net stop {NAME}   (or the tray menu)"))
}

pub fn uninstall() -> Result<String> {
    let mgr = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let svc = mgr.open_service(NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE)?;
    if svc.query_status()?.current_state != ServiceState::Stopped {
        let _ = svc.stop();
    }
    svc.delete()?;
    Ok(format!("Service \"{NAME}\" removed."))
}

static ARGS: std::sync::OnceLock<(IpAddr, u16)> = std::sync::OnceLock::new();

/// Entry for `glasshouse service-run` (called by the SCM).
pub fn run_dispatcher(ip: IpAddr, port: u16) -> Result<()> {
    let _ = ARGS.set((ip, port));
    service_dispatcher::start(NAME, ffi_service_main).context("service dispatcher (this command is for the Service Control Manager)")?;
    Ok(())
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_args: Vec<OsString>) {
    if let Err(e) = run_service() {
        tracing::error!("service failed: {e:#}");
    }
}

fn status(state: ServiceState, accept: ServiceControlAccept, code: u32) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(code),
        checkpoint: 0,
        wait_hint: Duration::from_secs(5),
        process_id: None,
    }
}

fn run_service() -> Result<()> {
    let (tx, rx) = mpsc::channel::<()>();
    let handle = service_control_handler::register(NAME, move |ev| match ev {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = tx.send(());
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    handle.set_service_status(status(ServiceState::Running, ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN, 0))?;

    let (ip, port) = *ARGS.get().context("missing arguments")?;
    let cfgdir = crate::config::data_dir()?;
    let mut exit = 0u32;
    'outer: loop {
        let child = unsafe { launch_in_console_session(ip, port, &cfgdir) };
        let (process, ok) = match child {
            Ok(p) => (p, true),
            Err(e) => {
                tracing::warn!("cannot launch helper ({e:#}); retrying");
                (HANDLE::default(), false)
            }
        };
        loop {
            if rx.recv_timeout(Duration::from_millis(500)).is_ok() {
                if ok {
                    unsafe {
                        let _ = TerminateProcess(process, 0);
                        let _ = CloseHandle(process);
                    }
                }
                break 'outer;
            }
            if !ok {
                std::thread::sleep(Duration::from_secs(3));
                break; // retry launch (e.g. nobody logged on yet)
            }
            if unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0 {
                let mut code = 0u32;
                unsafe {
                    let _ = GetExitCodeProcess(process, &mut code);
                    let _ = CloseHandle(process);
                }
                if code == 0 {
                    break 'outer; // user chose "Stop server": stop the service too
                }
                exit = code;
                std::thread::sleep(Duration::from_secs(2));
                break; // crashed: relaunch
            }
        }
    }
    handle.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty(), exit))?;
    Ok(())
}

unsafe fn launch_in_console_session(ip: IpAddr, port: u16, cfgdir: &std::path::Path) -> Result<HANDLE> {
    let session = WTSGetActiveConsoleSessionId();
    if session == 0xFFFF_FFFF {
        bail!("no active console session");
    }
    let mut tok = HANDLE::default();
    OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut tok)?;
    let mut dup = HANDLE::default();
    DuplicateTokenEx(tok, TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut dup)?;
    let _ = CloseHandle(tok);
    SetTokenInformation(dup, TokenSessionId, &session as *const u32 as *const _, 4)?;

    let mut env = std::ptr::null_mut();
    CreateEnvironmentBlock(&mut env, Some(dup), false)?;

    let exe = std::env::current_exe()?;
    let cmd = format!(
        "\"{}\" start --ip {ip} --port {port} --config-dir \"{}\"",
        exe.display(),
        cfgdir.display()
    );
    let mut cmd_w: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let r = CreateProcessAsUserW(
        Some(dup),
        PCWSTR::null(),
        Some(PWSTR(cmd_w.as_mut_ptr())),
        None,
        None,
        false,
        CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE,
        Some(env as *const _),
        PCWSTR::null(),
        &si,
        &mut pi,
    );
    let _ = DestroyEnvironmentBlock(env);
    let _ = CloseHandle(dup);
    r.context("CreateProcessAsUserW")?;
    let _ = CloseHandle(pi.hThread);
    Ok(pi.hProcess)
}
