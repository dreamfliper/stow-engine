//! Configuration (environment variables; limits as in `docs/spec.md` §14).
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `STOW_RELAY_LISTEN` | `127.0.0.1:8787` | listen address (the container image sets `0.0.0.0:18733`) |
//! | `STOW_RELAY_DATA_DIR` | `./data` | holds `relay.sqlite` (WAL), `backups/` and, by default, `admin-token` |
//! | `STOW_RELAY_ADMIN_TOKEN_FILE` | `<data dir>/admin-token` | the bootstrap/admin token; created (mode 0600) when missing |
//! | `STOW_RELAY_PLAIN_HTTP` | `lan` | `lan`: plain HTTP only for loopback, private, CGNAT, link-local and `.local` hosts; `any`: no check |
//! | `STOW_RELAY_BACKUP_INTERVAL_SECS` | `3600` | `VACUUM INTO` backup period; `0` turns backups off |
//! | `STOW_RELAY_BACKUP_KEEP` | `24` | backups kept |
//! | `RUST_LOG` | `info` | log filter (`tracing-subscriber` syntax) |
//!
//! Test-only limit overrides (the conformance suite, `crates/relay-conformance`). They are read only when
//! `STOW_RELAY_TEST_LIMITS=1` is set **and** `STOW_RELAY_LISTEN` is a loopback address; any `STOW_RELAY_TEST_*`
//! variable without the gate, the gate on a non-loopback address, or an unknown `STOW_RELAY_TEST_*` name refuses to
//! start, so a production relay cannot be weakened by a stray variable. Each override is logged as a warning at start.
//!
//! | Variable | Overrides |
//! |---|---|
//! | `STOW_RELAY_TEST_RATE_PER_SEC` | `Limits::rate_per_sec` (f64 ≥ 0) |
//! | `STOW_RELAY_TEST_RATE_BURST` | `Limits::rate_burst` (f64 ≥ 1) |
//! | `STOW_RELAY_TEST_PAIRING_PER_SEC` | `Limits::pairing_per_sec` (f64 ≥ 0) |
//! | `STOW_RELAY_TEST_PAIRING_BURST` | `Limits::pairing_burst` (f64 ≥ 1) |
//! | `STOW_RELAY_TEST_PAIRING_TTL_MS` | `Limits::pairing_ttl` (ms ≥ 1) |
//! | `STOW_RELAY_TEST_WS_PING_MS` | `Limits::ws_ping` (ms ≥ 1) |
//! | `STOW_RELAY_TEST_WS_IDLE_MS` | `Limits::ws_idle` (ms ≥ 1) |
//! | `STOW_RELAY_TEST_PULL_CHANGES` | `Limits::pull_changes` (≥ 1) |
//! | `STOW_RELAY_TEST_PULL_BYTES` | `Limits::pull_bytes` (bytes ≥ 1) |
//! | `STOW_RELAY_TEST_PUSH_CHANGES` | `Limits::push_changes` (≥ 1) |
//! | `STOW_RELAY_TEST_PUSH_BYTES` | `Limits::push_bytes` (bytes ≥ 1) |
//! | `STOW_RELAY_TEST_SNAPSHOT_BYTES` | `Limits::snapshot_bytes` (bytes ≥ 1) |
//! | `STOW_RELAY_TEST_QUOTA_BYTES` | `Limits::quota_bytes` (bytes ≥ 0) |

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

/// Plain-HTTP policy for the LAN phase (the LAN rule, `lan.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlainHttp {
    /// Requests must name a LAN host (see `lan::plain_http_allowed`) or arrive with `X-Forwarded-Proto: https`.
    Lan,
    /// No check (a TLS-terminating proxy that does not set `X-Forwarded-Proto`, or tests).
    Any,
}

/// The §14 limits plus the timing knobs tests shrink.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Decoded change body (also enforced by the engine's envelope check).
    pub body_bytes: usize,
    pub push_changes: usize,
    pub push_bytes: usize,
    pub pull_changes: usize,
    pub pull_bytes: usize,
    pub snapshot_bytes: usize,
    /// Requests per second per token, and the bucket size.
    pub rate_per_sec: f64,
    pub rate_burst: f64,
    /// Pairing attempts (all callers together, they carry no token): per second and burst.
    pub pairing_per_sec: f64,
    pub pairing_burst: f64,
    pub quota_bytes: u64,
    pub pairing_ttl: Duration,
    pub ws_ping: Duration,
    pub ws_idle: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            body_bytes: 1 << 20,
            push_changes: 200,
            push_bytes: 4 << 20,
            pull_changes: 1000,
            pull_bytes: 8 << 20,
            snapshot_bytes: 64 << 20,
            rate_per_sec: 20.0,
            rate_burst: 50.0,
            pairing_per_sec: 1.0,
            pairing_burst: 10.0,
            quota_bytes: 1 << 30,
            pairing_ttl: Duration::from_secs(600),
            ws_ping: Duration::from_secs(30),
            ws_idle: Duration::from_secs(90),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub listen: SocketAddr,
    pub data_dir: PathBuf,
    pub admin_token_file: PathBuf,
    pub plain_http: PlainHttp,
    /// `None` turns periodic backups off.
    pub backup_interval: Option<Duration>,
    pub backup_keep: usize,
    pub limits: Limits,
    /// The test-only overrides applied by `from_env` (`NAME=value`), logged as warnings at start; empty in production.
    pub test_overrides: Vec<String>,
}

/// The gate of the test-only limit overrides.
pub const TEST_GATE: &str = "STOW_RELAY_TEST_LIMITS";

/// The test-only override names (after `STOW_RELAY_TEST_`).
pub const TEST_OVERRIDES: &[&str] = &["RATE_PER_SEC", "RATE_BURST", "PAIRING_PER_SEC", "PAIRING_BURST", "PAIRING_TTL_MS", "WS_PING_MS", "WS_IDLE_MS", "PULL_CHANGES", "PULL_BYTES", "PUSH_CHANGES", "PUSH_BYTES", "SNAPSHOT_BYTES", "QUOTA_BYTES"];

impl Config {
    /// A config with defaults for `data_dir` (tests and the CLI build on it).
    pub fn new(data_dir: PathBuf) -> Config {
        Config {
            listen: "127.0.0.1:8787".parse().expect("literal"),
            admin_token_file: data_dir.join("admin-token"),
            data_dir,
            plain_http: PlainHttp::Lan,
            backup_interval: Some(Duration::from_secs(3600)),
            backup_keep: 24,
            limits: Limits::default(),
            test_overrides: Vec::new(),
        }
    }

    pub fn from_env() -> Result<Config, String> {
        // `vars_os`: a non-UTF-8 variable elsewhere in the environment must not stop the relay (`vars` panics on one).
        let vars: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .filter(|(k, _)| k.starts_with("STOW_RELAY_"))
            .collect();
        Config::from_vars(&vars)
    }

    /// `from_env` over a given set of variables (unit tests call it without touching the process environment).
    pub fn from_vars(vars: &BTreeMap<String, String>) -> Result<Config, String> {
        let var = |k: &str| vars.get(k).filter(|v| !v.is_empty()).cloned();
        let data_dir = PathBuf::from(var("STOW_RELAY_DATA_DIR").unwrap_or_else(|| "./data".into()));
        let mut c = Config::new(data_dir);
        if let Some(v) = var("STOW_RELAY_LISTEN") {
            c.listen = v.parse().map_err(|e| format!("STOW_RELAY_LISTEN={v}: {e}"))?;
        }
        if let Some(v) = var("STOW_RELAY_ADMIN_TOKEN_FILE") {
            c.admin_token_file = PathBuf::from(v);
        }
        if let Some(v) = var("STOW_RELAY_PLAIN_HTTP") {
            c.plain_http = match v.as_str() {
                "lan" => PlainHttp::Lan,
                "any" => PlainHttp::Any,
                _ => return Err(format!("STOW_RELAY_PLAIN_HTTP={v}: expected lan or any")),
            };
        }
        if let Some(v) = var("STOW_RELAY_BACKUP_INTERVAL_SECS") {
            let n: u64 = v.parse().map_err(|e| format!("STOW_RELAY_BACKUP_INTERVAL_SECS={v}: {e}"))?;
            c.backup_interval = (n > 0).then(|| Duration::from_secs(n));
        }
        if let Some(v) = var("STOW_RELAY_BACKUP_KEEP") {
            c.backup_keep = v.parse().map_err(|e| format!("STOW_RELAY_BACKUP_KEEP={v}: {e}"))?;
        }
        c.apply_test_overrides(vars)?;
        Ok(c)
    }

    /// The test-only limit overrides: refused unless the gate is set and the listen address is loopback.
    fn apply_test_overrides(&mut self, vars: &BTreeMap<String, String>) -> Result<(), String> {
        let gate = vars.get(TEST_GATE).map(String::as_str);
        let set: Vec<(&str, &str)> = vars
            .iter()
            .filter(|(k, _)| k.starts_with("STOW_RELAY_TEST_") && k.as_str() != TEST_GATE)
            .map(|(k, v)| (&k["STOW_RELAY_TEST_".len()..], v.as_str()))
            .collect();
        match gate {
            None if set.is_empty() => return Ok(()),
            None => return Err(format!("STOW_RELAY_TEST_{} is set without {TEST_GATE}=1; test-only overrides are refused", set[0].0)),
            Some("1") => {}
            Some(v) => return Err(format!("{TEST_GATE}={v}: expected 1")),
        }
        if !self.listen.ip().is_loopback() {
            return Err(format!("{TEST_GATE} is set but STOW_RELAY_LISTEN={} is not loopback; test-only overrides are refused", self.listen));
        }
        self.test_overrides.push(format!("{TEST_GATE}=1"));
        for (name, v) in set {
            let full = format!("STOW_RELAY_TEST_{name}");
            let bad = |why: &str| format!("{full}={v}: {why}");
            let num = |min: f64| -> Result<f64, String> {
                v.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= min).ok_or_else(|| bad(&format!("expected a number ≥ {min}")))
            };
            let int = |min: u64| -> Result<u64, String> { v.parse::<u64>().ok().filter(|n| *n >= min).ok_or_else(|| bad(&format!("expected an integer ≥ {min}"))) };
            let l = &mut self.limits;
            match name {
                "RATE_PER_SEC" => l.rate_per_sec = num(0.0)?,
                "RATE_BURST" => l.rate_burst = num(1.0)?,
                "PAIRING_PER_SEC" => l.pairing_per_sec = num(0.0)?,
                "PAIRING_BURST" => l.pairing_burst = num(1.0)?,
                "PAIRING_TTL_MS" => l.pairing_ttl = Duration::from_millis(int(1)?),
                "WS_PING_MS" => l.ws_ping = Duration::from_millis(int(1)?),
                "WS_IDLE_MS" => l.ws_idle = Duration::from_millis(int(1)?),
                "PULL_CHANGES" => l.pull_changes = int(1)? as usize,
                "PULL_BYTES" => l.pull_bytes = int(1)? as usize,
                "PUSH_CHANGES" => l.push_changes = int(1)? as usize,
                "PUSH_BYTES" => l.push_bytes = int(1)? as usize,
                "SNAPSHOT_BYTES" => l.snapshot_bytes = int(1)? as usize,
                "QUOTA_BYTES" => l.quota_bytes = int(0)?,
                _ => return Err(format!("{full}: unknown test-only override (known: {})", TEST_OVERRIDES.join(", "))),
            }
            self.test_overrides.push(format!("{full}={v}"));
        }
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("relay.sqlite")
    }

    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn test_overrides_need_the_gate_and_loopback() {
        let c = Config::from_vars(&vars(&[])).unwrap();
        assert!(c.test_overrides.is_empty());
        assert_eq!(c.limits.rate_per_sec, 20.0);

        let err = Config::from_vars(&vars(&[("STOW_RELAY_TEST_RATE_PER_SEC", "1000")])).unwrap_err();
        assert!(err.contains("without STOW_RELAY_TEST_LIMITS"), "{err}");
        let err = Config::from_vars(&vars(&[("STOW_RELAY_TEST_LIMITS", "yes")])).unwrap_err();
        assert!(err.contains("expected 1"), "{err}");
        for listen in ["0.0.0.0:18733", "192.168.1.2:8787", "[::]:8787"] {
            let err = Config::from_vars(&vars(&[("STOW_RELAY_LISTEN", listen), ("STOW_RELAY_TEST_LIMITS", "1")])).unwrap_err();
            assert!(err.contains("not loopback"), "{listen}: {err}");
        }
        let err = Config::from_vars(&vars(&[("STOW_RELAY_TEST_LIMITS", "1"), ("STOW_RELAY_TEST_RATE", "1")])).unwrap_err();
        assert!(err.contains("unknown"), "{err}");
        let err = Config::from_vars(&vars(&[("STOW_RELAY_TEST_LIMITS", "1"), ("STOW_RELAY_TEST_WS_PING_MS", "0")])).unwrap_err();
        assert!(err.contains("≥ 1"), "{err}");

        let c = Config::from_vars(&vars(&[
            ("STOW_RELAY_LISTEN", "[::1]:9000"),
            ("STOW_RELAY_TEST_LIMITS", "1"),
            ("STOW_RELAY_TEST_RATE_PER_SEC", "0.5"),
            ("STOW_RELAY_TEST_PAIRING_TTL_MS", "400"),
            ("STOW_RELAY_TEST_PULL_CHANGES", "5"),
            ("STOW_RELAY_TEST_QUOTA_BYTES", "0"),
        ]))
        .unwrap();
        assert_eq!(c.limits.rate_per_sec, 0.5);
        assert_eq!(c.limits.pairing_ttl, Duration::from_millis(400));
        assert_eq!(c.limits.pull_changes, 5);
        assert_eq!(c.limits.quota_bytes, 0);
        assert_eq!(c.test_overrides.len(), 5);
        // The gate alone changes nothing.
        let c = Config::from_vars(&vars(&[("STOW_RELAY_TEST_LIMITS", "1")])).unwrap();
        assert_eq!(c.limits.push_changes, 200);
    }
}
