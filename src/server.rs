//! Accept loop: private-LAN policy, one client at a time, authentication with
//! lockout, pre-auth timeout, and clean teardown (release stuck input).

use crate::auth::{AuthOutcome, Authenticator};
use crate::config::Config;
use crate::netpolicy;
use crate::state::{Control, UiEvent, UiSink};
use anyhow::{Context, Result};
use ironrdp_server::{
    CliprdrServerFactory, CredentialDecision, CredentialValidationError, CredentialValidator, Credentials, RdpServer,
    RdpServerDisplay, RdpServerInputHandler, SoundServerFactory,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tracing::{debug, error, info, warn};

/// Everything platform specific for one client session.
pub struct SessionBackends {
    pub display: Box<dyn RdpServerDisplay>,
    pub input: Box<dyn RdpServerInputHandler>,
    pub cliprdr: Option<Box<dyn CliprdrServerFactory>>,
    pub sound: Option<Box<dyn SoundServerFactory>>,
}

pub struct Platform {
    /// Called for each accepted connection (fresh state every time).
    pub make_session: Box<dyn Fn() -> Result<SessionBackends> + Send + Sync>,
    /// Called when a session ends: release any keys / buttons still held.
    pub release_input: Box<dyn Fn() + Send + Sync>,
}

/// Defence in depth: input and screen are only served once the credential validator
/// has explicitly accepted this session, regardless of how ironrdp sequences things.
struct BoxedInput(Box<dyn RdpServerInputHandler>, Arc<AtomicBool>);
impl RdpServerInputHandler for BoxedInput {
    fn keyboard(&mut self, e: ironrdp_server::KeyboardEvent) {
        if self.1.load(Ordering::SeqCst) {
            self.0.keyboard(e)
        }
    }
    fn mouse(&mut self, e: ironrdp_server::MouseEvent) {
        if self.1.load(Ordering::SeqCst) {
            self.0.mouse(e)
        }
    }
}

struct BoxedDisplay(Box<dyn RdpServerDisplay>, Arc<AtomicBool>);
#[async_trait::async_trait]
impl RdpServerDisplay for BoxedDisplay {
    async fn size(&mut self) -> ironrdp_server::DesktopSize {
        self.0.size().await
    }
    async fn request_initial_size(&mut self, s: ironrdp_server::DesktopSize) -> ironrdp_server::DesktopSize {
        self.0.request_initial_size(s).await
    }
    async fn updates(&mut self) -> Result<Box<dyn ironrdp_server::RdpServerDisplayUpdates>> {
        anyhow::ensure!(self.1.load(Ordering::SeqCst), "refusing to stream the screen to an unauthenticated session");
        self.0.updates().await
    }
    fn request_layout(&mut self, l: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        self.0.request_layout(l)
    }
}

struct Validator {
    auth: Arc<Authenticator>,
    authed: Arc<AtomicBool>,
    peer: Arc<Mutex<Option<SocketAddr>>>,
    ui: Arc<dyn UiSink>,
}

#[async_trait::async_trait]
impl CredentialValidator for Validator {
    async fn validate(&self, c: &Credentials) -> Result<CredentialDecision, CredentialValidationError> {
        let (user, pass) = (c.username.clone(), c.password.clone());
        let auth = self.auth.clone();
        // Argon2 is deliberately slow: keep it off the async executor.
        let outcome = tokio::task::spawn_blocking(move || auth.check(&user, &pass))
            .await
            .unwrap_or(AuthOutcome::Rejected);
        let peer = *self.peer.lock().unwrap();
        match outcome {
            AuthOutcome::Accepted => {
                self.authed.store(true, Ordering::SeqCst);
                if let Some(p) = peer {
                    self.ui.event(UiEvent::Connected(p));
                }
                Ok(CredentialDecision::Accept)
            }
            AuthOutcome::Rejected => {
                // Never log the supplied username/password.
                warn!(?peer, "authentication failed");
                if let Some(p) = peer {
                    self.ui.event(UiEvent::AuthFailed(p));
                }
                Ok(CredentialDecision::Reject)
            }
            AuthOutcome::LockedOut(d) => {
                warn!(?peer, "login refused: locked out");
                self.ui.event(UiEvent::LockedOut(d));
                Ok(CredentialDecision::Reject)
            }
        }
    }
}

pub async fn run(
    cfg: Config,
    bind: SocketAddr,
    ui: Arc<dyn UiSink>,
    ctl: Control,
    platform: Platform,
) -> Result<()> {
    netpolicy::validate_bind(bind.ip(), cfg.allow_public).map_err(anyhow::Error::msg)?;
    let tls = crate::tls::load()?;
    let acceptor = tls.make_acceptor()?;
    let auth = Arc::new(Authenticator::new(
        cfg.username.clone(),
        cfg.password_hash.clone(),
        cfg.max_failed_attempts,
        Duration::from_secs(cfg.lockout_seconds),
    ));

    let listener = TcpListener::bind(bind).await.with_context(|| format!("binding {bind}"))?;
    info!("listening on {bind} (TLS, password authentication required)");
    ui.event(UiEvent::Listening(bind));

    let mut stop = ctl.subscribe_stop();
    loop {
        let (stream, peer) = tokio::select! {
            _ = stop.changed() => break,
            r = listener.accept() => match r {
                Ok(v) => v,
                Err(e) => { warn!("accept failed: {e}"); continue; }
            },
        };
        let _ = stream.set_nodelay(true);
        let peer_ip: IpAddr = netpolicy::normalize(peer.ip());
        if !netpolicy::client_allowed(peer_ip, cfg.allow_public) {
            warn!(%peer, "rejected non-private client");
            ui.event(UiEvent::Rejected(peer));
            continue; // stream dropped
        }
        if let Some(d) = auth.locked_for() {
            warn!(%peer, remaining_s = d.as_secs(), "rejected: locked out");
            ui.event(UiEvent::LockedOut(d));
            continue;
        }

        let backends = match (platform.make_session)() {
            Ok(b) => b,
            Err(e) => {
                error!("cannot start session: {e:#}");
                ui.event(UiEvent::Info(format!("Cannot start session: {e:#}")));
                continue;
            }
        };
        let authed = Arc::new(AtomicBool::new(false));
        let peer_cell = Arc::new(Mutex::new(Some(peer)));
        let validator = Arc::new(Validator { auth: auth.clone(), authed: authed.clone(), peer: peer_cell, ui: ui.clone() });

        let mut rdp = RdpServer::builder()
            .with_addr(bind)
            .with_tls(acceptor.clone())
            .with_input_handler(BoxedInput(backends.input, authed.clone()))
            .with_display_handler(BoxedDisplay(backends.display, authed.clone()))
            .with_cliprdr_factory(backends.cliprdr)
            .with_sound_factory(backends.sound)
            .with_credential_validator(Some(validator))
            .build();

        let mut disc = ctl.subscribe_disconnect();
        disc.borrow_and_update();
        let deadline = Duration::from_secs(cfg.auth_timeout_seconds.max(5));
        let authed_t = authed.clone();
        let auth_timeout = async move {
            tokio::time::sleep(deadline).await;
            if authed_t.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(auth_timeout);

        info!(%peer, "client connected, starting handshake");
        let started = std::time::Instant::now();
        let mut stop_all = false;
        {
            let session = rdp.run_connection(stream);
            tokio::pin!(session);
            loop {
                tokio::select! {
                    r = &mut session => {
                        match r {
                            Ok(()) => info!(%peer, "client disconnected"),
                            Err(e) => info!(%peer, "session ended: {e:#}"),
                        }
                        break;
                    }
                    _ = disc.changed() => { info!(%peer, "disconnect requested from tray"); break; }
                    _ = stop.changed() => { stop_all = true; break; }
                    _ = &mut auth_timeout => { warn!(%peer, "authentication timeout"); break; }
                    r = listener.accept() => {
                        // One client at a time: refuse extra connections immediately.
                        if let Ok((_s, p)) = r { warn!(peer = %p, "busy: refusing second client"); }
                    }
                }
            }
        }
        drop(rdp);
        (platform.release_input)();
        if authed.load(Ordering::SeqCst) {
            ui.event(UiEvent::Disconnected);
        }
        debug!(elapsed_s = started.elapsed().as_secs(), "session cleaned up");
        if stop_all {
            break;
        }
    }
    info!("server stopped");
    Ok(())
}
