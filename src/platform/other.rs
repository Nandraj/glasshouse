use crate::config::Config;
use crate::display::{PatternSource, ScreenDisplay};
use crate::input::{Button, Geometry, InputBackend, InputHandler, SharedInput, Toggle};
use crate::server::{Platform, SessionBackends};
use crate::state::{Control, ConsoleUi, UiSink};
use anyhow::Result;
use std::sync::{Arc, Mutex};

struct LogBackend;
impl InputBackend for LogBackend {
    fn geometry(&mut self) -> Geometry {
        Geometry { origin_x: 0, origin_y: 0, width: 1280, height: 720, virt_x: 0, virt_y: 0, virt_w: 1280, virt_h: 720 }
    }
    fn move_abs(&mut self, nx: i32, ny: i32) {
        tracing::debug!(nx, ny, "mouse move");
    }
    fn button(&mut self, b: Button, down: bool) {
        tracing::debug!(?b, down, "mouse button");
    }
    fn wheel(&mut self, d: i32, h: bool) {
        tracing::debug!(d, h, "wheel");
    }
    fn key_scancode(&mut self, c: u8, e: bool, d: bool) {
        tracing::debug!(c, e, d, "key");
    }
    fn key_unicode(&mut self, u: u16, d: bool) {
        tracing::debug!(u, d, "unicode key");
    }
    fn toggle_state(&mut self) -> (bool, bool, bool) {
        (false, false, false)
    }
    fn tap_toggle(&mut self, w: Toggle) {
        tracing::debug!(?w, "toggle");
    }
}

pub fn init_process() {}

pub fn build(cfg: &Config, _ctl: &Control, _ui: Arc<dyn UiSink>, _test_pattern: bool) -> Result<Platform> {
    let input = Arc::new(Mutex::new(InputHandler::new(LogBackend)));
    let input2 = input.clone();
    let fps = cfg.max_fps;
    Ok(Platform {
        make_session: Box::new(move || {
            Ok(SessionBackends {
                display: Box::new(ScreenDisplay::new(
                    Box::new(|| Ok(Box::new(PatternSource::new(1280, 720, true)) as _)),
                    fps,
                )),
                input: Box::new(SharedInput(input.clone())),
                cliprdr: None,
                sound: None,
            })
        }),
        release_input: Box::new(move || input2.lock().unwrap().release_all()),
    })
}

/// Run `body` (the async server) with whatever UI the platform has. Here: console only.
pub fn run_with_ui(_ctl: Control, body: Box<dyn FnOnce(Arc<dyn UiSink>) + Send>) {
    body(Arc::new(ConsoleUi));
}

pub fn signal_stop() -> Result<()> {
    anyhow::bail!("`glasshouse stop` is only available on Windows; press Ctrl+C in the server console")
}

pub fn single_instance() -> Result<Option<Box<dyn std::any::Any>>> {
    Ok(Some(Box::new(())))
}

pub fn add_firewall_rule(port: u16, _ip: Option<std::net::IpAddr>) -> Result<String> {
    Ok(format!("(skipped: firewall rule is Windows only; port {port})"))
}

pub fn remove_firewall_rule() -> Result<String> {
    Ok("(skipped: Windows only)".into())
}

pub fn local_private_ips() -> Vec<std::net::IpAddr> {
    Vec::new()
}

pub fn install_service(_ip: std::net::IpAddr, _port: u16) -> Result<String> {
    anyhow::bail!("the secure-desktop service is Windows only")
}
pub fn uninstall_service() -> Result<String> {
    anyhow::bail!("the secure-desktop service is Windows only")
}
pub fn run_service_dispatcher(_ip: std::net::IpAddr, _port: u16) -> Result<()> {
    anyhow::bail!("the secure-desktop service is Windows only")
}
