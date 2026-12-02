//! Windows implementation of the platform layer.

mod audio;
mod capture;
mod clip;
mod dxgi;
mod gdi;
mod input;
mod secure;
mod service;
mod sys;
mod tray;

use crate::config::Config;
use crate::display::ScreenDisplay;
use crate::input::{InputHandler, SharedInput};
use crate::server::{Platform, SessionBackends};
use crate::state::{Control, UiSink};
use anyhow::Result;
use std::sync::{Arc, Mutex};

pub use service::{install as install_service, run_dispatcher as run_service_dispatcher, uninstall as uninstall_service};
pub use sys::{add_firewall_rule, init_process, local_private_ips, remove_firewall_rule, signal_stop, single_instance};

pub fn build(cfg: &Config, _ctl: &Control, ui: Arc<dyn UiSink>, test_pattern: bool) -> Result<Platform> {
    let backend = input::WinInput::new(cfg.secure_desktop);
    let handler = Arc::new(Mutex::new(InputHandler::new(backend)));
    let h2 = handler.clone();
    let (fps, secure_desktop) = (cfg.max_fps, cfg.secure_desktop);
    let clip_opts = clip::ClipOptions {
        files: cfg.file_transfer,
        download_dir: cfg.download_dir(),
        limits: crate::transfer::Limits { max_total_bytes: cfg.max_transfer_mb * 1024 * 1024, ..Default::default() },
    };
    let clipboard_enabled = cfg.clipboard;
    let audio_enabled = cfg.audio;
    Ok(Platform {
        make_session: Box::new(move || {
            let factory: crate::display::SourceFactory = if test_pattern {
                Box::new(|| Ok(Box::new(crate::display::PatternSource::new(1280, 720, true)) as _))
            } else {
                Box::new(move || capture::AutoSource::new(secure_desktop).map(|s| Box::new(s) as _))
            };
            Ok(SessionBackends {
                display: Box::new(ScreenDisplay::new(factory, fps)),
                input: Box::new(SharedInput(handler.clone())),
                cliprdr: clipboard_enabled
                    .then(|| Box::new(clip::ClipboardFactory::new(clip_opts.clone(), ui.clone())) as Box<dyn ironrdp_server::CliprdrServerFactory>),
                sound: audio_enabled
                    .then(|| Box::new(audio::AudioFactory::new()) as Box<dyn ironrdp_server::SoundServerFactory>),
            })
        }),
        release_input: Box::new(move || h2.lock().unwrap().release_all()),
    })
}

/// Tray icon on the main thread (always shown), server on a worker thread.
pub fn run_with_ui(ctl: Control, body: Box<dyn FnOnce(Arc<dyn UiSink>) + Send>) {
    let tray = match tray::Tray::create(ctl.clone()) {
        Ok(t) => t,
        Err(e) => {
            // No tray means we would be running invisibly. Refuse to do that.
            eprintln!("cannot create tray icon ({e:#}); refusing to run without a visible indicator");
            return;
        }
    };
    sys::spawn_stop_listener(ctl.clone());
    let sink = tray.sink();
    let handle = std::thread::Builder::new()
        .name("glasshouse-server".into())
        .spawn(move || {
            body(sink);
            tray::request_exit();
        })
        .expect("spawn server thread");
    tray.run_message_loop();
    ctl.stop_server();
    let _ = handle.join();
}
