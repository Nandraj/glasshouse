use glasshouse::{auth, config, netpolicy, platform, server, state, tls};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use config::Config;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "glasshouse", version, about = "Share your Windows desktop over RDP on your private LAN")]
struct Cli {
    /// Use this directory for config.toml and the TLS identity (default: per-user config dir).
    #[arg(long, global = true, env = "GLASSHOUSE_CONFIG_DIR")]
    config_dir: Option<std::path::PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create the account, TLS certificate and (optionally) the firewall rule.
    Setup {
        /// Private LAN IP the server will bind to (stored; can be overridden at start).
        #[arg(long)]
        ip: Option<IpAddr>,
        #[arg(long, default_value_t = 3390)]
        port: u16,
        /// User name clients must supply.
        #[arg(long)]
        username: Option<String>,
        /// Do not offer to create the Windows Firewall rule.
        #[arg(long)]
        no_firewall: bool,
    },
    /// Start the server in this console (tray icon is always shown on Windows).
    Start {
        #[arg(long)]
        ip: Option<IpAddr>,
        #[arg(long)]
        port: Option<u16>,
        /// Serve an animated test pattern instead of the real desktop.
        #[arg(long)]
        test_pattern: bool,
    },
    /// Stop a running server.
    Stop,
    /// Remove the Windows Firewall rule created by setup.
    RemoveFirewall,
    /// Print private IPv4 addresses of this machine.
    Ips,
    /// Windows: install the manual-start service that enables lock screen / UAC sharing (admin).
    InstallService {
        #[arg(long)]
        ip: Option<IpAddr>,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Windows: remove the service.
    UninstallService,
    /// (internal) entry point used by the Service Control Manager.
    #[command(hide = true)]
    ServiceRun {
        #[arg(long)]
        ip: IpAddr,
        #[arg(long)]
        port: u16,
    },
}

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("glasshouse=info,ironrdp_server=warn")))
        .init();
}

fn prompt(msg: &str) -> Result<String> {
    print!("{msg}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

fn setup(ip: Option<IpAddr>, port: u16, username: Option<String>, no_firewall: bool) -> Result<()> {
    let ip = match ip {
        Some(ip) => ip,
        None => {
            let cands = platform::local_private_ips();
            if let Some(first) = cands.first() {
                let s = prompt(&format!("LAN IP to bind to {cands:?} [{first}]: "))?;
                if s.is_empty() { *first } else { s.parse().context("invalid IP")? }
            } else {
                prompt("LAN IP to bind to (e.g. 192.168.1.10): ")?.parse().context("invalid IP")?
            }
        }
    };
    let mut cfg = Config { port, bind_ip: Some(ip), ..Config::default() };
    netpolicy::validate_bind(ip, cfg.allow_public).map_err(anyhow::Error::msg)?;

    cfg.username = match username {
        Some(u) => u,
        None => prompt("Username clients must use: ")?,
    };
    if cfg.username.is_empty() {
        bail!("username must not be empty");
    }
    println!("Password must be at least {} characters.", auth::MIN_PASSWORD_LEN);
    let pw = loop {
        let p1 = rpassword::prompt_password("Password: ")?;
        if let Err(e) = auth::check_password_policy(&p1) {
            println!("  {e}");
            continue;
        }
        let p2 = rpassword::prompt_password("Repeat password: ")?;
        if p1 != p2 {
            println!("  passwords do not match");
            continue;
        }
        break p1;
    };
    println!("Hashing password (Argon2id)...");
    cfg.password_hash = auth::hash_password(&pw)?;
    drop(pw);
    cfg.save()?;
    let fp = tls::generate(Some(ip))?;
    println!("\nConfig:      {}", config::config_path()?.display());
    println!("Certificate: {}", config::cert_path()?.display());
    println!("SHA-256 fingerprint (compare with the certificate prompt in mstsc on first connect):\n  {}", fp.0);

    if !no_firewall {
        let a = prompt(&format!("\nCreate Windows Firewall rule for TCP {port} (Private profile only; needs admin)? [y/N] "))?;
        if a.eq_ignore_ascii_case("y") {
            match platform::add_firewall_rule(port, Some(ip)) {
                Ok(m) => println!("{m}"),
                Err(e) => println!("Firewall rule not created: {e:#}"),
            }
        }
    }
    println!("\nSetup complete. Start with:  glasshouse start --ip {ip} --port {port}");
    Ok(())
}

fn start(ip: Option<IpAddr>, port: Option<u16>, test_pattern: bool) -> Result<()> {
    let cfg = Config::load()?;
    let ip = ip.or(cfg.bind_ip).context("no bind IP: pass --ip <private LAN address>")?;
    let port = port.unwrap_or(cfg.port);
    let bind = SocketAddr::new(ip, port);
    netpolicy::validate_bind(ip, cfg.allow_public).map_err(anyhow::Error::msg)?;
    let _guard = match platform::single_instance()? {
        Some(g) => g,
        None => bail!("glasshouse is already running (use `glasshouse stop`)"),
    };
    platform::init_process();

    let ctl = state::Control::new();
    let ctl2 = ctl.clone();
    platform::run_with_ui(
        ctl.clone(),
        Box::new(move |ui: Arc<dyn state::UiSink>| {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
            rt.block_on(async move {
                let c = ctl2.clone();
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    c.stop_server();
                });
                let platform = match platform::build(&cfg, &ctl2, ui.clone(), test_pattern) {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::error!("platform init failed: {e:#}");
                        return;
                    }
                };
                if let Err(e) = server::run(cfg, bind, ui, ctl2, platform).await {
                    tracing::error!("server error: {e:#}");
                }
            });
        }),
    );
    Ok(())
}

fn main() -> Result<()> {
    init_logging();
    let cli = Cli::parse();
    if let Some(d) = &cli.config_dir {
        // SAFETY: single-threaded at this point (before the runtime and any worker threads start).
        unsafe { std::env::set_var("GLASSHOUSE_CONFIG_DIR", d) };
    }
    match cli.cmd {
        Cmd::Setup { ip, port, username, no_firewall } => setup(ip, port, username, no_firewall),
        Cmd::Start { ip, port, test_pattern } => start(ip, port, test_pattern),
        Cmd::Stop => platform::signal_stop(),
        Cmd::RemoveFirewall => {
            println!("{}", platform::remove_firewall_rule()?);
            Ok(())
        }
        Cmd::InstallService { ip, port } => {
            let mut cfg = Config::load()?;
            let ip = ip.or(cfg.bind_ip).context("no bind IP: pass --ip")?;
            let port = port.unwrap_or(cfg.port);
            cfg.secure_desktop = true;
            cfg.save()?;
            println!("{}", platform::install_service(ip, port)?);
            Ok(())
        }
        Cmd::UninstallService => {
            let mut cfg = Config::load()?;
            cfg.secure_desktop = false;
            cfg.save()?;
            println!("{}", platform::uninstall_service()?);
            Ok(())
        }
        Cmd::ServiceRun { ip, port } => platform::run_service_dispatcher(ip, port),
        Cmd::Ips => {
            for ip in platform::local_private_ips() {
                println!("{ip}");
            }
            Ok(())
        }
    }
}
