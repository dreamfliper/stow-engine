//! `cmd`: any relay, started by a shell command (`STOW_CONFORMANCE_CMD`, run with `sh -c` in its own process
//! group). For every instance the command gets, in its environment:
//!
//! | Variable | Meaning |
//! |---|---|
//! | `STOW_CONFORMANCE_DATA_DIR` | an empty temporary directory, the same across this instance's restarts |
//! | `STOW_CONFORMANCE_PORT` | a free 127.0.0.1 port, the same across restarts |
//! | `STOW_RELAY_TEST_LIMITS=1`, `STOW_RELAY_TEST_*` | limit overrides (only when the target declares `limits`) |
//!
//! The rest of the caller's environment is passed on (`PATH` and `HOME` for the command's own tools), except every
//! `STOW_RELAY_*` variable but `STOW_RELAY_BIN` (which names a binary to the command, not a relay setting): a stray
//! override in the caller's shell must not change the relay under test, as the `rust` launcher's `env_clear` ensures.
//!
//! Its first stdout line, once the relay serves, is the handshake (one JSON object):
//!
//! ```json
//! {"url": "http://127.0.0.1:8787", "admin_token": "…", "pairing_command": "…", "evict_command": "…"}
//! ```
//!
//! `url` is required. A pairing code comes from `POST /v1/admin/pairing-codes` with `admin_token`, or else from
//! `pairing_command` (`sh -c`; its trimmed stdout is the code). `evict_command` backs the `evict` capability.
//! `login_command` backs `login`: it gets `STOW_CONFORMANCE_LOGIN_IDENTITY` and `STOW_CONFORMANCE_LOGIN_PURPOSE`, runs a
//! whole browser sign-in of that test identity against its fake Google, and prints one JSON object: the fields of the
//! app's callback (`code` and `email`, or `error`) and the PKCE `verifier`. Every command gets `STOW_CONFORMANCE_URL`
//! and `STOW_CONFORMANCE_DATA_DIR`.
//!
//! The capabilities are declared by `STOW_CONFORMANCE_CAPS` (comma-separated `Cap::name`s); a restart stops the
//! process group (TERM, or KILL for a hard restart) and runs the command again. `STOW_CONFORMANCE_START_SECS`
//! (default 60) bounds the wait for a handshake.

use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::proc::{Proc, TempDir, free_port};
use crate::{Cap, Caps, Instance, Launcher, Limits};

pub struct CmdLauncher {
    cmd: String,
    caps: Caps,
    wait: Duration,
}

impl CmdLauncher {
    pub fn from_env() -> CmdLauncher {
        let cmd = std::env::var("STOW_CONFORMANCE_CMD").ok().filter(|c| !c.is_empty()).expect("STOW_CONFORMANCE_TARGET=cmd needs STOW_CONFORMANCE_CMD");
        let caps = std::env::var("STOW_CONFORMANCE_CAPS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Cap::parse(s).unwrap_or_else(|| panic!("STOW_CONFORMANCE_CAPS: unknown capability {s}")))
            .collect();
        let wait = Duration::from_secs(std::env::var("STOW_CONFORMANCE_START_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60));
        CmdLauncher { cmd, caps, wait }
    }
}

impl Launcher for CmdLauncher {
    fn name(&self) -> &str {
        "cmd"
    }

    fn caps(&self) -> &Caps {
        &self.caps
    }

    fn start(&self, limits: &Limits) -> Box<dyn Instance> {
        let mut i = CmdInstance {
            cmd: self.cmd.clone(),
            wait: self.wait,
            limits: limits.clone(),
            port: free_port(),
            hs: Value::Null,
            proc: None,
            admin_cap: self.caps.contains(&Cap::Admin),
            login_cap: self.caps.contains(&Cap::Login),
            dir: TempDir::new("cmd"),
        };
        i.launch();
        Box::new(i)
    }
}

struct CmdInstance {
    cmd: String,
    wait: Duration,
    limits: Limits,
    port: u16,
    hs: Value,
    proc: Option<Proc>,
    admin_cap: bool,
    login_cap: bool,
    dir: TempDir,
}

impl CmdInstance {
    fn launch(&mut self) {
        let mut c = Command::new("sh");
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(|k| k.starts_with("STOW_RELAY_") && k != "STOW_RELAY_BIN") {
                c.env_remove(&k);
            }
        }
        c.arg("-c").arg(&self.cmd).env("STOW_CONFORMANCE_DATA_DIR", &self.dir.0).env("STOW_CONFORMANCE_PORT", self.port.to_string());
        if !self.limits.is_empty() {
            c.env("STOW_RELAY_TEST_LIMITS", "1");
            for (k, v) in &self.limits {
                c.env(format!("STOW_RELAY_TEST_{k}"), v);
            }
        }
        let (p, line) = Proc::spawn_handshake(c, &self.dir.0.join("cmd.log"), self.wait);
        self.proc = Some(p);
        let line = line.unwrap_or_else(|e| panic!("cmd target: {e}"));
        let hs: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("cmd target: the handshake is not JSON ({e}): {line}"));
        let url = hs["url"].as_str().unwrap_or_else(|| panic!("cmd target: the handshake has no url: {line}")).trim_end_matches('/').to_string();
        if let Some(old) = self.hs["url"].as_str() {
            assert_eq!(old, url, "cmd target: a restart must keep the URL");
        }
        if self.login_cap {
            assert!(hs["login_command"].is_string(), "cmd target declares `login` but its handshake has no login_command");
        }
        if self.admin_cap {
            assert!(hs["admin_token"].is_string(), "cmd target declares `admin` but its handshake has no admin_token");
        }
        assert!(hs["admin_token"].is_string() || hs["pairing_command"].is_string(), "cmd target: the handshake needs admin_token or pairing_command");
        self.hs = hs;
        self.hs["url"] = Value::String(url);
    }

    fn run(&self, key: &str) -> String {
        self.run_with(key, &[])
    }

    fn run_with(&self, key: &str, env: &[(&str, &str)]) -> String {
        let script = self.hs[key].as_str().unwrap_or_else(|| panic!("cmd target: no {key} in the handshake"));
        let mut c = Command::new("sh");
        c.arg("-c").arg(script).env("STOW_CONFORMANCE_URL", self.url()).env("STOW_CONFORMANCE_DATA_DIR", &self.dir.0);
        for (k, v) in env {
            c.env(k, v);
        }
        let out = c
            .output()
            .unwrap_or_else(|e| panic!("{key}: {e}"));
        assert!(out.status.success(), "{key} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
}

impl Instance for CmdInstance {
    fn url(&self) -> String {
        self.hs["url"].as_str().expect("url").to_string()
    }

    fn pairing_code(&self) -> String {
        match self.hs["admin_token"].as_str() {
            Some(t) => super::admin_pairing_code(&self.url(), t),
            None => self.run("pairing_command"),
        }
    }

    fn admin_token(&self) -> Option<String> {
        self.hs["admin_token"].as_str().map(str::to_string)
    }

    fn restart(&mut self, hard: bool) {
        if let Some(mut p) = self.proc.take() {
            p.stop(hard);
        }
        self.launch();
    }

    fn evict(&mut self) {
        self.run("evict_command");
    }

    fn login(&self, identity: &str, purpose: &str) -> Value {
        let out = self.run_with("login_command", &[("STOW_CONFORMANCE_LOGIN_IDENTITY", identity), ("STOW_CONFORMANCE_LOGIN_PURPOSE", purpose)]);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("login_command printed no JSON object ({e}): {out}"))
    }
}

impl Drop for CmdInstance {
    fn drop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            p.stop(false);
        }
    }
}
