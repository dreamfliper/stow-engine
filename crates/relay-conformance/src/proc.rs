//! Child processes for launchers: a free loopback port, a temporary directory, a process group that is always
//! stopped (`Drop`), output to a log file rather than an unread pipe.
//!
//! A relay must not outlive the test process even when `Drop` never runs (Ctrl-C, a CI timeout, SIGKILL): every
//! group gets a watchdog, `sh` in its own process group blocked reading a pipe whose only writer is the test
//! process. When that process dies the pipe reaches EOF and the watchdog KILLs the relay's group. The temporary
//! directories of test processes that died are removed by the next test process that makes one (`TempDir::new`).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(0);
static SWEEP: std::sync::Once = std::sync::Once::new();

const PREFIX: &str = "stow-conformance-";

/// Removes the temporary directories of earlier test processes that are gone (killed before `Drop` ran). Only
/// directories named `stow-conformance-<pid>-…` whose pid no longer runs are touched; nothing is signalled.
fn sweep_dead_dirs() {
    let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else { return };
    let me = std::process::id();
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.strip_prefix(PREFIX)).and_then(|r| r.split('-').next()).and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        if pid != me && !alive(pid) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Whether a process with this pid exists (whoever owns it): `ps -p`.
fn alive(pid: u32) -> bool {
    Command::new("ps").args(["-p", &pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status().map_or(true, |s| s.success())
}

/// A free port on 127.0.0.1 (bound and released; a launcher retries when it is taken meanwhile).
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).expect("a free port").port()
}

/// A fresh, empty directory under the system temp dir; `TempDir` removes it on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        SWEEP.call_once(sweep_dead_dirs);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("{PREFIX}{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("temp dir");
        TempDir(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `n` random bytes as hex, from `/dev/urandom`.
pub fn random_hex(n: usize) -> String {
    use std::io::Read;
    let mut b = vec![0u8; n];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("/dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The last `n` bytes of a log file, for failure messages.
pub fn log_tail(path: &Path) -> String {
    let s = std::fs::read_to_string(path).unwrap_or_default();
    let cut = s.len().saturating_sub(4000);
    let cut = (cut..s.len()).find(|i| s.is_char_boundary(*i)).unwrap_or(s.len());
    s[cut..].to_string()
}

fn signal_group(pgid: u32, sig: &str) -> bool {
    Command::new("kill").args(["-s", sig, "--", &format!("-{pgid}")]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// The watchdog of a process group: KILLs the group when its stdin (held by this process only) reaches EOF.
fn watchdog(pgid: u32) -> Child {
    Command::new("sh")
        .arg("-c")
        .arg(r#"read _ ; kill -s KILL -- "-$1" 2>/dev/null"#)
        .arg("watchdog")
        .arg(pgid.to_string())
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn the watchdog: {e}"))
}

/// A child in its own process group; stopping it signals the whole group. A watchdog kills the group if this
/// process dies without stopping it.
pub struct Proc {
    child: Child,
    watchdog: Option<Child>,
    pub log: PathBuf,
}

impl Proc {
    fn prepare(cmd: &mut Command, log: &Path) -> std::fs::File {
        let f = std::fs::OpenOptions::new().create(true).append(true).open(log).expect("log file");
        cmd.process_group(0).stdin(Stdio::null()).stderr(f.try_clone().expect("log file"));
        f
    }

    /// Starts `cmd` with stdout and stderr appended to `log`.
    pub fn spawn(mut cmd: Command, log: &Path) -> Proc {
        let f = Proc::prepare(&mut cmd, log);
        cmd.stdout(f);
        let child = cmd.spawn().unwrap_or_else(|e| panic!("spawn {cmd:?}: {e}"));
        Proc { watchdog: Some(watchdog(child.id())), child, log: log.to_path_buf() }
    }

    /// Starts `cmd` and returns its first stdout line within `wait` (the rest of stdout and all of stderr go to `log`).
    pub fn spawn_handshake(mut cmd: Command, log: &Path, wait: Duration) -> (Proc, Result<String, String>) {
        let f = Proc::prepare(&mut cmd, log);
        cmd.stdout(Stdio::piped());
        let mut child = cmd.spawn().unwrap_or_else(|e| panic!("spawn {cmd:?}: {e}"));
        let out = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut r = BufReader::new(out);
            let mut first = String::new();
            let _ = r.read_line(&mut first);
            let _ = tx.send(first);
            let mut f = f;
            let mut line = String::new();
            while r.read_line(&mut line).is_ok_and(|n| n > 0) {
                let _ = f.write_all(line.as_bytes());
                line.clear();
            }
        });
        let p = Proc { watchdog: Some(watchdog(child.id())), child, log: log.to_path_buf() };
        let first = match rx.recv_timeout(wait) {
            Ok(l) if !l.trim().is_empty() => Ok(l.trim().to_string()),
            Ok(_) => Err(format!("the command printed no handshake line; log:\n{}", log_tail(log))),
            Err(_) => Err(format!("no handshake line within {wait:?}; log:\n{}", log_tail(log))),
        };
        (p, first)
    }

    pub fn exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }

    /// TERM (or KILL when `hard`) to the group, then waits for every member; KILL after 10 s.
    pub fn stop(&mut self, hard: bool) {
        // The watchdog first, so it can never signal a group id that has been reused meanwhile.
        if let Some(mut w) = self.watchdog.take() {
            let _ = w.kill();
            let _ = w.wait();
        }
        let pgid = self.child.id();
        signal_group(pgid, if hard { "KILL" } else { "TERM" });
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let _ = self.child.try_wait();
            // `kill -0` on the group: true while any member lives (the reaped leader no longer counts).
            if !signal_group(pgid, "0") {
                break;
            }
            if Instant::now() > end {
                signal_group(pgid, "KILL");
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.wait();
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stop(false);
    }
}

/// Polls `GET /healthz` until it answers 200; `Err` when the process exits first or `wait` passes. With `admin`,
/// one `GET /v1/admin/devices` with that token then proves the answering relay is this one and not another
/// process on the same port (a `free_port` race, or a restart on a port taken meanwhile).
pub fn wait_healthy(url: &str, p: &mut Proc, wait: Duration, admin: Option<&str>) -> Result<(), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(2))).build().into();
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if p.exited() {
            return Err(format!("the relay exited; log:\n{}", log_tail(&p.log)));
        }
        if agent.get(&format!("{url}/healthz")).call().is_ok_and(|r| r.status() == 200) {
            if let Some(t) = admin {
                let st = agent.get(&format!("{url}/v1/admin/devices")).header("Authorization", &format!("Bearer {t}")).call().map(|r| r.status().as_u16());
                if !matches!(st, Ok(200)) {
                    return Err(format!("{url} answers, but not as this relay (admin probe: {st:?}); log:\n{}", log_tail(&p.log)));
                }
            }
            if p.exited() {
                return Err(format!("the relay exited; log:\n{}", log_tail(&p.log)));
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("not healthy within {wait:?}; log:\n{}", log_tail(&p.log)))
}
