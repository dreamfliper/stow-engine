//! `stow-relay`: the optional store-and-forward sync peer (`docs/spec.md` §13). One account (personal phase), SQLite
//! in WAL mode, axum.
//!
//! The envelope check (`Envelope::from_json`: shape, `cid`, body ≤ 1 MiB decoded, ≤ 64 deps) and the summary
//! codec come from `stow-engine`, so the relay and the replicas share one definition of the wire format.

pub mod api;
pub mod config;
pub mod db;
pub mod lan;
pub mod util;

use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use tokio::sync::watch;

pub use config::{Config, Limits, PlainHttp};

/// Reads the admin token from `path`, or creates the file (mode 0600) with a new token.
pub fn load_or_create_admin_token(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let t = s.trim().to_string();
            if t.len() < 16 {
                return Err(format!("{}: the admin token must be at least 16 characters", path.display()));
            }
            Ok(t)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let token = util::new_token();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            f.write_all(format!("{token}\n").as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
            tracing::info!(file = %path.display(), "created a new admin token");
            Ok(token)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Serves until `shutdown` resolves, then closes WebSockets, finishes in-flight requests and checkpoints the
/// WAL. Also runs the periodic backup.
pub async fn run(cfg: Config, listener: tokio::net::TcpListener, shutdown: impl Future<Output = ()> + Send + 'static) -> Result<(), String> {
    util::private_dir(&cfg.data_dir)?;
    for o in &cfg.test_overrides {
        tracing::warn!(override = %o, "test-only limit override in effect");
    }
    let admin_token = load_or_create_admin_token(&cfg.admin_token_file)?;
    let db = db::Db::open(&cfg.db_path())?;
    let (stop_tx, stop_rx) = watch::channel(false);
    let state = Arc::new(api::AppState::new(db, cfg.clone(), &admin_token, stop_rx.clone()));
    tracing::info!(
        listen = %listener.local_addr().map(|a| a.to_string()).unwrap_or_default(),
        relay_id = %state.relay_id,
        changes = state.db.lock().map(|d| d.change_count()).unwrap_or(0),
        admin_token = %api::token_tag(&admin_token),
        "relay started"
    );

    if let Some(every) = cfg.backup_interval {
        let (db_path, dir, keep, mut stop) = (cfg.db_path(), cfg.backup_dir(), cfg.backup_keep, stop_rx.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tick.tick() => {
                        let (p, d) = (db_path.clone(), dir.clone());
                        match tokio::task::spawn_blocking(move || db::backup(&p, &d, keep)).await {
                            Ok(Ok(file)) => tracing::info!(file = %file.display(), "backup written"),
                            Ok(Err(e)) => tracing::error!(error = %e, "backup failed"),
                            Err(e) => tracing::error!(error = %e, "backup task failed"),
                        }
                    }
                }
            }
        });
    }

    let app = api::router(state.clone());
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            tracing::info!("shutting down");
            let _ = stop_tx.send(true);
        })
        .await
        .map_err(|e| e.to_string())?;
    let db = state.db.clone();
    let _ = tokio::task::spawn_blocking(move || db.lock().unwrap_or_else(|p| p.into_inner()).checkpoint()).await;
    tracing::info!("stopped");
    Ok(())
}

/// Resolves on SIGTERM or SIGINT.
pub async fn termination() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

/// A relay running on its own thread and runtime (tests, embedding). Stopped by `stop` or on drop.
pub struct Running {
    pub addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<Result<(), String>>>,
}

impl Running {
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn stop(mut self) -> Result<(), String> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> Result<(), String> {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        match self.thread.take() {
            Some(t) => t.join().map_err(|_| "relay thread panicked".to_string())?,
            None => Ok(()),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

/// Binds `cfg.listen` (port 0 picks a free port) and serves on a background thread.
pub fn spawn(cfg: Config) -> Result<Running, String> {
    let std_listener = std::net::TcpListener::bind(cfg.listen).map_err(|e| format!("{}: {e}", cfg.listen))?;
    std_listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let addr = std_listener.local_addr().map_err(|e| e.to_string())?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let thread = std::thread::Builder::new()
        .name("stow-relay".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().map_err(|e| e.to_string())?;
            rt.block_on(async move {
                let listener = match tokio::net::TcpListener::from_std(std_listener) {
                    Ok(l) => l,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return Err(e.to_string());
                    }
                };
                let _ = ready_tx.send(Ok(()));
                run(cfg, listener, async move {
                    let _ = rx.await;
                })
                .await
            })
        })
        .map_err(|e| e.to_string())?;
    ready_rx.recv().map_err(|_| "relay thread exited early".to_string())??;
    Ok(Running { addr, stop: Some(tx), thread: Some(thread) })
}
