//! End to end: a real RDP client handshake (ironrdp) against the real server code path:
//! TLS, credential validation, wrong passwords, lockout and the single-client rule.

use ironrdp_connector::sspi::generator::NetworkRequest;
use ironrdp_connector::{ClientConnector, Config, ConnectorResult, Credentials, DesktopSize, ServerName};
use ironrdp_server::tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use ironrdp_server::tokio_rustls::rustls::pki_types::{CertificateDer, ServerName as TlsName, UnixTime};
use ironrdp_server::tokio_rustls::rustls::{self, DigitallySignedStruct, SignatureScheme};
use ironrdp_server::tokio_rustls::TlsConnector;
use ironrdp_tokio::{NetworkClient, TokioFramed};
use glasshouse::config::Config as AppConfig;
use glasshouse::state::{Control, UiEvent, UiSink};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpStream;

#[derive(Debug)]
struct NoVerify;
impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &TlsName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

struct NoNet;
impl NetworkClient for NoNet {
    async fn send(&mut self, _: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        unreachable!("CredSSP is disabled")
    }
}

fn client_config(user: &str, pass: &str) -> Config {
    Config {
        desktop_size: DesktopSize { width: 1280, height: 720 },
        desktop_scale_factor: 0,
        enable_tls: true,
        enable_credssp: false,
        credentials: Credentials::UsernamePassword { username: user.into(), password: pass.into() },
        domain: None,
        client_build: 0,
        client_name: "e2e".into(),
        keyboard_type: ironrdp_pdu::gcc::KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".into(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        platform: ironrdp_pdu::rdp::capability_sets::MajorPlatformType::UNSPECIFIED,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        performance_flags: Default::default(),
        license_cache: None,
        timezone_info: Default::default(),
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: true,
        multitransport_flags: None,
    }
}

/// Returns the live connection on success so callers can keep the session open.
async fn login(addr: SocketAddr, user: &str, pass: &str) -> Result<impl Sized, String> {
    let tcp = TcpStream::connect(addr).await.map_err(|e| format!("tcp: {e}"))?;
    let local = tcp.local_addr().unwrap();
    let mut framed = TokioFramed::new(tcp);
    let mut connector = ClientConnector::new(client_config(user, pass), local);
    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await.map_err(|e| format!("begin: {e}"))?;
    let tcp = framed.into_inner_no_leftover();
    let tls_cfg = rustls::ClientConfig::builder().dangerous().with_custom_certificate_verifier(Arc::new(NoVerify)).with_no_client_auth();
    let tls = TlsConnector::from(Arc::new(tls_cfg))
        .connect(TlsName::try_from("localhost").unwrap(), tcp)
        .await
        .map_err(|e| format!("tls: {e}"))?;
    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = TokioFramed::new(tls);
    ironrdp_tokio::connect_finalize(upgraded, connector, &mut framed, &mut NoNet, ServerName::new("localhost"), Vec::new(), None)
        .await
        .map_err(|e| format!("finalize: {e}"))?;
    // The server validates credentials *after* the client-side handshake completes and then
    // sends an access-denied error and closes. An accepted session keeps streaming frames.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
    while let Ok(r) = tokio::time::timeout_at(deadline, framed.read_pdu()).await {
        r.map_err(|e| format!("closed by server: {e}"))?;
    }
    Ok(framed)
}

#[derive(Default)]
struct Events(Mutex<Vec<UiEvent>>);
impl UiSink for Events {
    fn event(&self, ev: UiEvent) {
        self.0.lock().unwrap().push(ev);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auth_lockout_and_single_client() {
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: set once at the start of the only test in this binary, before other threads read it.
    unsafe { std::env::set_var("GLASSHOUSE_CONFIG_DIR", dir.path()) };

    let cfg = AppConfig {
        username: "alice".into(),
        password_hash: glasshouse::auth::hash_password("correct horse battery").unwrap(),
        max_failed_attempts: 3,
        lockout_seconds: 2,
        auth_timeout_seconds: 5,
        clipboard: false,
        audio: false,
        ..AppConfig::default()
    };
    glasshouse::tls::generate(Some("127.0.0.1".parse().unwrap())).unwrap();

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let ctl = Control::new();
    let ui = Arc::new(Events::default());
    let platform = glasshouse::platform::build(&cfg, &ctl, ui.clone(), true).unwrap();
    // ironrdp's server future is !Send: run it on its own runtime thread, like `main` does.
    let (ui2, ctl2) = (ui.clone(), ctl.clone());
    let server = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        rt.block_on(glasshouse::server::run(cfg, addr, ui2, ctl2, platform))
    });
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 1. correct credentials connect
    let a = login(addr, "alice", "correct horse battery").await.expect("valid login must work");

    // 2. a second client while the first is connected is refused
    assert!(login(addr, "alice", "correct horse battery").await.is_err(), "second client must be refused");
    drop(a);
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 3. wrong password / wrong user rejected
    assert!(login(addr, "alice", "wrong password!!").await.is_err());
    assert!(login(addr, "mallory", "correct horse battery").await.is_err());

    // 4. third failure triggers lockout; correct password is refused while locked
    assert!(login(addr, "alice", "wrong password!!").await.is_err());
    assert!(login(addr, "alice", "correct horse battery").await.is_err(), "must be locked out");
    assert!(ui.0.lock().unwrap().iter().any(|e| matches!(e, UiEvent::LockedOut(_))));

    // 5. lockout expires
    tokio::time::sleep(Duration::from_millis(2300)).await;
    let b = login(addr, "alice", "correct horse battery").await.expect("login after lockout");
    drop(b);

    ctl.stop_server();
    server.join().expect("server thread").expect("server exits cleanly");
}
