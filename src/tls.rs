//! Self-signed TLS identity, generated once at setup.

use crate::config;
use anyhow::{Context, Result};
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use sha2::{Digest, Sha256};
use std::net::IpAddr;

pub struct Fingerprint(pub String);

/// Create (or replace) the certificate. SANs: the bind IP, `localhost`, and the host name.
pub fn generate(ip: Option<IpAddr>) -> Result<Fingerprint> {
    let mut sans = vec![SanType::DnsName("localhost".try_into()?)];
    if let Some(ip) = ip {
        sans.push(SanType::IpAddress(ip));
    }
    if let Ok(h) = hostname() {
        if let Ok(n) = h.try_into() {
            sans.push(SanType::DnsName(n));
        }
    }
    let mut params = CertificateParams::default();
    params.subject_alt_names = sans;
    params.distinguished_name.push(DnType::CommonName, "glasshouse");
    // rcgen default validity is very long; cap at ~5 years.
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(5 * 365);
    let key = KeyPair::generate().context("generating key")?;
    let cert = params.self_signed(&key).context("self-signing")?;
    let (cp, kp) = (config::cert_path()?, config::key_path()?);
    std::fs::write(&cp, cert.pem())?;
    std::fs::write(&kp, key.serialize_pem())?;
    config::restrict_permissions(&kp);
    Ok(fingerprint_of(cert.der()))
}

pub fn fingerprint_of(der: &[u8]) -> Fingerprint {
    let d = Sha256::digest(der);
    Fingerprint(d.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":"))
}

fn hostname() -> Result<String> {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).context("no hostname")
}

pub fn load() -> Result<ironrdp_server::TlsIdentityCtx> {
    let (cp, kp) = (config::cert_path()?, config::key_path()?);
    ironrdp_server::TlsIdentityCtx::init_from_paths(&cp, &kp)
        .context("loading TLS identity (run `glasshouse setup`)")
}
