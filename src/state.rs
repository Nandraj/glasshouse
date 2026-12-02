//! Shared control / UI plumbing between the server loop, the tray and the CLI.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub enum UiEvent {
    Listening(SocketAddr),
    Connected(SocketAddr),
    Disconnected,
    AuthFailed(SocketAddr),
    LockedOut(Duration),
    Rejected(SocketAddr),
    Info(String),
}

/// Something that can show events to the user (tray + notifications, or console).
pub trait UiSink: Send + Sync {
    fn event(&self, ev: UiEvent);
}

pub struct ConsoleUi;
impl UiSink for ConsoleUi {
    fn event(&self, ev: UiEvent) {
        tracing::info!(?ev, "ui");
    }
}

/// Commands from the tray / stop command into the server loop.
#[derive(Clone)]
pub struct Control {
    disconnect: Arc<watch::Sender<u64>>,
    stop: Arc<watch::Sender<bool>>,
}

impl Control {
    pub fn new() -> Self {
        Self { disconnect: Arc::new(watch::channel(0).0), stop: Arc::new(watch::channel(false).0) }
    }
    pub fn disconnect_client(&self) {
        self.disconnect.send_modify(|g| *g += 1);
    }
    pub fn stop_server(&self) {
        self.stop.send_replace(true);
    }
    pub fn subscribe_disconnect(&self) -> watch::Receiver<u64> {
        self.disconnect.subscribe()
    }
    pub fn subscribe_stop(&self) -> watch::Receiver<bool> {
        self.stop.subscribe()
    }
}

impl Default for Control {
    fn default() -> Self {
        Self::new()
    }
}
