//! `stow-relay [serve | pair | backup | healthcheck]` — configuration comes from the environment
//! (see `config.rs`).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

use stow_relay::{Config, db};

const USAGE: &str = "usage: stow-relay [serve | pair | backup | healthcheck]
  serve        run the relay (default)
  pair         print a one-time pairing code (valid 10 minutes); works while the relay runs
  backup       write one VACUUM INTO backup now
  healthcheck  GET /healthz on the configured listen address; exit 0 when healthy
Environment: STOW_RELAY_LISTEN, STOW_RELAY_DATA_DIR, STOW_RELAY_ADMIN_TOKEN_FILE,
  STOW_RELAY_PLAIN_HTTP (lan|any), STOW_RELAY_BACKUP_INTERVAL_SECS, STOW_RELAY_BACKUP_KEEP, RUST_LOG;
  test only (loopback, with STOW_RELAY_TEST_LIMITS=1): STOW_RELAY_TEST_* limit overrides, see README";

fn main() -> ExitCode {
    let cmd = std::env::args().nth(1).unwrap_or_else(|| "serve".into());
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("stow-relay: {e}");
            return ExitCode::from(2);
        }
    };
    let result = match cmd.as_str() {
        "serve" => serve(cfg),
        "pair" => pair(&cfg),
        "backup" => db::backup(&cfg.db_path(), &cfg.backup_dir(), cfg.backup_keep).map(|p| println!("{}", p.display())),
        "healthcheck" => healthcheck(cfg.listen),
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("stow-relay: {e}");
            ExitCode::FAILURE
        }
    }
}

fn serve(cfg: Config) -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(false)
        .init();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::bind(cfg.listen).await.map_err(|e| format!("{}: {e}", cfg.listen))?;
        stow_relay::run(cfg, listener, stow_relay::termination()).await
    })
}

fn pair(cfg: &Config) -> Result<(), String> {
    stow_relay::util::private_dir(&cfg.data_dir)?;
    let conn = db::open_connection(&cfg.db_path()).map_err(|e| e.to_string())?;
    let (code, expires) = db::create_pairing_code(&conn, db::PERSONAL_ACCOUNT, cfg.limits.pairing_ttl).map_err(|e| e.to_string())?;
    println!("{code}");
    eprintln!("one-time pairing code, valid until {expires}");
    Ok(())
}

/// A dependency-free HTTP/1.0 GET for the container HEALTHCHECK (the image has no curl).
fn healthcheck(listen: SocketAddr) -> Result<(), String> {
    let mut addr = listen;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() { [127, 0, 0, 1].into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
    }
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| format!("{addr}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(3))).map_err(|e| e.to_string())?;
    let host = if addr.is_ipv4() { "127.0.0.1".to_string() } else { "[::1]".to_string() };
    write!(s, "GET /healthz HTTP/1.0\r\nHost: {host}\r\n\r\n").map_err(|e| e.to_string())?;
    let mut buf = String::new();
    s.read_to_string(&mut buf).map_err(|e| e.to_string())?;
    let status = buf.lines().next().unwrap_or("");
    if status.split(' ').nth(1) == Some("200") { Ok(()) } else { Err(format!("unhealthy: {status}")) }
}
