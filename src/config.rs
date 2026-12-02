//! Persistent configuration (`config.toml`) plus the TLS identity files.
//!
//! Only the *Argon2id hash* of the password is stored, never the password.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub username: String,
    /// Argon2id PHC string.
    pub password_hash: String,
    /// Address the server binds to (must be private unless `allow_public`).
    pub bind_ip: Option<IpAddr>,
    pub port: u16,
    /// Frame-rate cap for screen capture.
    pub max_fps: u32,
    /// Failed logins before lockout.
    pub max_failed_attempts: u32,
    pub lockout_seconds: u64,
    /// Seconds a client may take to authenticate before being dropped.
    pub auth_timeout_seconds: u64,
    pub clipboard: bool,
    pub file_transfer: bool,
    /// Directory where files received from the client are stored.
    pub download_dir: Option<PathBuf>,
    /// Maximum size of one file transfer from the client (MiB).
    pub max_transfer_mb: u64,
    pub audio: bool,
    /// Accept clients from non-private (public) addresses. DANGEROUS: off by default.
    pub allow_public: bool,
    /// Windows only: follow the secure desktop (lock screen / UAC). Requires SYSTEM.
    pub secure_desktop: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            username: String::new(),
            password_hash: String::new(),
            bind_ip: None,
            port: 3390,
            max_fps: 30,
            max_failed_attempts: 5,
            lockout_seconds: 300,
            auth_timeout_seconds: 30,
            clipboard: true,
            file_transfer: true,
            download_dir: None,
            max_transfer_mb: 1024,
            audio: true,
            allow_public: false,
            secure_desktop: false,
        }
    }
}

pub fn data_dir() -> Result<PathBuf> {
    // Override for tests and for the SYSTEM service helper (which must use the installing user's files).
    if let Some(d) = std::env::var_os("GLASSHOUSE_CONFIG_DIR") {
        let d = PathBuf::from(d);
        std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
        return Ok(d);
    }
    let dirs = directories::ProjectDirs::from("", "", "glasshouse").context("cannot determine config directory")?;
    let d = dirs.config_dir().to_path_buf();
    std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
    Ok(d)
}

pub fn config_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("config.toml"))
}
pub fn cert_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("server-cert.pem"))
}
pub fn key_path() -> Result<PathBuf> {
    Ok(data_dir()?.join("server-key.pem"))
}

impl Config {
    pub fn load() -> Result<Self> {
        let p = config_path()?;
        let s = std::fs::read_to_string(&p).with_context(|| format!("reading {} (run `glasshouse setup` first)", p.display()))?;
        let c: Config = toml::from_str(&s).with_context(|| format!("parsing {}", p.display()))?;
        anyhow::ensure!(!c.password_hash.is_empty() && !c.username.is_empty(), "config has no credentials; run `glasshouse setup`");
        Ok(c)
    }

    pub fn save(&self) -> Result<()> {
        let p = config_path()?;
        let s = toml::to_string_pretty(self)?;
        std::fs::write(&p, s).with_context(|| format!("writing {}", p.display()))?;
        restrict_permissions(&p);
        Ok(())
    }

    pub fn download_dir(&self) -> PathBuf {
        self.download_dir.clone().unwrap_or_else(|| {
            directories::UserDirs::new()
                .and_then(|d| d.download_dir().map(|p| p.to_path_buf()))
                .unwrap_or_else(std::env::temp_dir)
                .join("glasshouse")
        })
    }
}

/// Best effort: on Unix chmod 600. On Windows the per-user profile ACL already applies.
pub fn restrict_permissions(p: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = p;
}
