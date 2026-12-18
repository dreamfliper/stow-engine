//! `rust`: `crates/relay/target/debug/stow-relay serve` (built once per test process; `STOW_RELAY_BIN` names another binary)
//! on a free 127.0.0.1 port with a temporary data directory, its own admin token file and backups off. Limits go in
//! as `STOW_RELAY_TEST_*`. The environment is cleared, so a `STOW_RELAY_*` of the caller's cannot leak in.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use crate::proc::{Proc, TempDir, free_port, random_hex, wait_healthy};
use crate::{Cap, Caps, Instance, Launcher, Limits};

pub struct RustLauncher {
    bin: PathBuf,
    caps: Caps,
}

impl RustLauncher {
    pub fn new() -> RustLauncher {
        let bin = match std::env::var("STOW_RELAY_BIN") {
            Ok(b) if !b.is_empty() => PathBuf::from(b),
            _ => build(),
        };
        let caps = [Cap::Restart, Cap::KillRestart, Cap::Limits, Cap::Admin, Cap::WsServerIdle].into_iter().collect();
        RustLauncher { bin, caps }
    }
}

impl Default for RustLauncher {
    fn default() -> RustLauncher {
        RustLauncher::new()
    }
}

/// `cargo build --bin stow-relay` for `crates/relay`, into `crates/relay/target`, so the suite never runs a stale
/// binary.
fn build() -> PathBuf {
    let relay = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../relay"));
    let target = relay.join("target");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = Command::new(cargo)
        .args(["build", "--quiet", "--bin", "stow-relay", "--manifest-path"])
        .arg(relay.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .output()
        .expect("run cargo build for crates/relay");
    assert!(out.status.success(), "building crates/relay failed:\n{}", String::from_utf8_lossy(&out.stderr));
    target.join("debug").join("stow-relay")
}

impl Launcher for RustLauncher {
    fn name(&self) -> &str {
        "rust"
    }

    fn caps(&self) -> &Caps {
        &self.caps
    }

    fn start(&self, limits: &Limits) -> Box<dyn Instance> {
        let dir = TempDir::new("rust");
        let admin = random_hex(24);
        let admin_file = dir.0.join("admin-token");
        std::fs::write(&admin_file, format!("{admin}\n")).expect("admin token file");
        let mut i = RustInstance { bin: self.bin.clone(), admin, admin_file, limits: limits.clone(), port: 0, proc: None, dir };
        let mut last = String::new();
        for _ in 0..5 {
            i.port = free_port();
            match i.launch() {
                Ok(()) => return Box::new(i),
                Err(e) => last = e,
            }
        }
        panic!("the rust relay did not start: {last}");
    }
}

struct RustInstance {
    bin: PathBuf,
    admin: String,
    admin_file: PathBuf,
    limits: Limits,
    port: u16,
    proc: Option<Proc>,
    // Last: dropped after the process has stopped.
    dir: TempDir,
}

impl RustInstance {
    fn launch(&mut self) -> Result<(), String> {
        let mut cmd = Command::new(&self.bin);
        cmd.arg("serve")
            .env_clear()
            .env("STOW_RELAY_DATA_DIR", self.dir.0.join("data"))
            .env("STOW_RELAY_LISTEN", format!("127.0.0.1:{}", self.port))
            .env("STOW_RELAY_ADMIN_TOKEN_FILE", &self.admin_file)
            .env("STOW_RELAY_BACKUP_INTERVAL_SECS", "0")
            .env("RUST_LOG", "warn");
        if !self.limits.is_empty() {
            cmd.env("STOW_RELAY_TEST_LIMITS", "1");
            for (k, v) in &self.limits {
                cmd.env(format!("STOW_RELAY_TEST_{k}"), v);
            }
        }
        let mut p = Proc::spawn(cmd, &self.dir.0.join("relay.log"));
        match wait_healthy(&self.url(), &mut p, Duration::from_secs(20), Some(&self.admin)) {
            Ok(()) => {
                self.proc = Some(p);
                Ok(())
            }
            Err(e) => {
                p.stop(true);
                Err(e)
            }
        }
    }
}

impl Instance for RustInstance {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn pairing_code(&self) -> String {
        super::admin_pairing_code(&self.url(), &self.admin)
    }

    fn admin_token(&self) -> Option<String> {
        Some(self.admin.clone())
    }

    fn restart(&mut self, hard: bool) {
        if let Some(mut p) = self.proc.take() {
            p.stop(hard);
        }
        // The same port again (the client keys its token to the URL); retry while the old socket lingers.
        let mut last = String::new();
        for _ in 0..50 {
            match self.launch() {
                Ok(()) => return,
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the rust relay did not restart on port {}: {last}", self.port);
    }

    fn evict(&mut self) {
        panic!("the rust target has no eviction");
    }
}

impl Drop for RustInstance {
    fn drop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            p.stop(false);
        }
    }
}
