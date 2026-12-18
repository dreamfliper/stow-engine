//! Test support: start the real relay on `127.0.0.1:0` with a temporary data directory, pair devices over
//! HTTP, and a scripted HTTP client that runs a `stow-todo` replica's exchange (§12.4) against it.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use stow_todo::causal::{Summary, summary_from_json, summary_to_json};
use stow_todo::change::{Cid, Dep, Envelope, base64_decode, base64_encode};
use stow_todo::hlc::{DeviceId, Stamp};
use stow_todo::register::canonical_json;
use stow_todo::replica::Replica;
use stow_todo::snapshot::Snapshot;
use stow_todo::transport::Mix;
use stow_relay::{Config, PlainHttp, Running};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A fresh directory under the system temp dir, removed by `Relay`'s drop.
pub fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("stow-relay-test-{}-{tag}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

pub fn test_config(dir: &PathBuf) -> Config {
    let mut c = Config::new(dir.clone());
    c.listen = "127.0.0.1:0".parse().unwrap();
    c.plain_http = PlainHttp::Lan;
    c.backup_interval = None;
    // Tests talk fast; the rate limit has its own test.
    c.limits.rate_per_sec = 10_000.0;
    c.limits.rate_burst = 10_000.0;
    c.limits.pairing_per_sec = 10_000.0;
    c.limits.pairing_burst = 10_000.0;
    c
}

pub struct Relay {
    pub run: Option<Running>,
    pub dir: PathBuf,
    pub cfg: Config,
    pub admin: String,
    keep_dir: bool,
}

impl Relay {
    pub fn start(tag: &str, tweak: impl FnOnce(&mut Config)) -> Relay {
        let dir = temp_dir(tag);
        let mut cfg = test_config(&dir);
        tweak(&mut cfg);
        Relay::start_with(dir, cfg)
    }

    pub fn start_with(dir: PathBuf, cfg: Config) -> Relay {
        let run = stow_relay::spawn(cfg.clone()).expect("relay starts");
        let admin = wait_admin_token(&cfg);
        Relay { run: Some(run), dir, cfg, admin, keep_dir: false }
    }

    pub fn url(&self) -> String {
        self.run.as_ref().unwrap().url()
    }

    /// Stops the server and starts it again on the same data directory (new port).
    pub fn restart(&mut self) {
        self.run.take().unwrap().stop().expect("clean stop");
        self.run = Some(stow_relay::spawn(self.cfg.clone()).expect("relay restarts"));
    }

    /// Starts again after `stop` (same data directory, new port).
    pub fn restart_stopped(&mut self) {
        assert!(self.run.is_none());
        self.run = Some(stow_relay::spawn(self.cfg.clone()).expect("relay restarts"));
    }

    pub fn stop(&mut self) {
        if let Some(r) = self.run.take() {
            r.stop().expect("clean stop");
        }
    }

    pub fn admin_client(&self) -> Client {
        Client::new(&self.url(), Some(&self.admin))
    }

    /// Pairs a device through the admin pairing-code endpoint and `POST /v1/devices`.
    pub fn pair(&self, device: &str, name: &str) -> (Client, i64) {
        let (s, code) = self.admin_client().post("/v1/admin/pairing-codes", &json!({}));
        assert_eq!(s, 200, "{code}");
        let anon = Client::new(&self.url(), None);
        let (s, v) = anon.post(
            "/v1/devices",
            &json!({ "pairing_code": code["code"], "device_id": device, "name": name, "client_version": "0.1.0" }),
        );
        assert_eq!(s, 200, "{v}");
        (Client::new(&self.url(), v["device_token"].as_str()), v["token_id"].as_i64().unwrap())
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop();
        if !self.keep_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// The admin token file is written by the server at start; wait for it.
fn wait_admin_token(cfg: &Config) -> String {
    for _ in 0..200 {
        if let Ok(s) = std::fs::read_to_string(&cfg.admin_token_file)
            && !s.trim().is_empty()
        {
            return s.trim().to_string();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("admin token file never appeared");
}

pub struct Client {
    pub base: String,
    pub token: Option<String>,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(base: &str, token: Option<&str>) -> Client {
        let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(30))).build().into();
        Client { base: base.to_string(), token: token.map(str::to_string), agent }
    }

    fn finish(resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> (u16, Value) {
        let mut r = resp.expect("HTTP request");
        let status = r.status().as_u16();
        let text = r.body_mut().with_config().limit(200 << 20).read_to_string().expect("body");
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    fn auth<B>(&self, rb: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(t) => rb.header("Authorization", &format!("Bearer {t}")),
            None => rb,
        }
    }

    pub fn get(&self, path: &str) -> (u16, Value) {
        Client::finish(self.auth(self.agent.get(&format!("{}{path}", self.base))).call())
    }

    pub fn delete(&self, path: &str) -> (u16, Value) {
        Client::finish(self.auth(self.agent.delete(&format!("{}{path}", self.base))).call())
    }

    pub fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        self.post_raw(path, body.to_string())
    }

    pub fn post_raw(&self, path: &str, body: String) -> (u16, Value) {
        Client::finish(self.auth(self.agent.post(&format!("{}{path}", self.base))).header("Content-Type", "application/json").send(body))
    }

    pub fn put(&self, path: &str, body: &Value) -> (u16, Value) {
        Client::finish(
            self.auth(self.agent.put(&format!("{}{path}", self.base))).header("Content-Type", "application/json").send(body.to_string()),
        )
    }

    pub fn push(&self, envs: &[Envelope]) -> (u16, Value) {
        let changes: Vec<Value> = envs.iter().map(Envelope::to_json).collect();
        self.post("/v1/push", &json!({ "changes": changes }))
    }

    /// The statuses of a successful push, in order.
    pub fn push_ok(&self, envs: &[Envelope]) -> Vec<String> {
        let (s, v) = self.push(envs);
        assert_eq!(s, 200, "{v}");
        v["results"].as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap().to_string()).collect()
    }

    pub fn summary(&self) -> Summary {
        let (s, v) = self.get("/v1/summary");
        assert_eq!(s, 200, "{v}");
        summary_from_json(&v["chains"]).expect("summary")
    }

    /// Every page of a pull against `have`.
    pub fn pull_all(&self, have: &Summary, limit: usize) -> (Vec<Envelope>, usize) {
        let mut page = Value::Null;
        let mut out = Vec::new();
        let mut pages = 0;
        loop {
            let (s, v) = self.post("/v1/pull", &json!({ "have": summary_to_json(have), "page": page, "limit": limit }));
            assert_eq!(s, 200, "{v}");
            pages += 1;
            for e in v["changes"].as_array().unwrap() {
                out.push(Envelope::from_json(e).expect("the relay returns valid envelopes"));
            }
            if v["page"].is_null() {
                return (out, pages);
            }
            page = v["page"].clone();
        }
    }
}

// ---------------------------------------------------------------------------------------------- opaque envelopes

pub fn dev(n: u64) -> DeviceId {
    DeviceId::new(n).unwrap()
}

/// A valid envelope with an opaque body (`enc` is not `json-v1`; the relay must not care).
pub fn opaque(device: DeviceId, dseq: u64, prev: Option<Cid>, deps: Vec<Dep>, body: &[u8]) -> Envelope {
    let mut e = Envelope {
        v: 1,
        cid: Cid([0; 16]),
        device,
        dseq,
        prev,
        deps,
        hlc: Stamp::new(1_794_700_000_000 + dseq, 0, device).unwrap(),
        enc: "aead-v1+json-v1".into(),
        body: base64_encode(body),
    };
    e.cid = e.compute_cid();
    e
}

/// `n` chained opaque envelopes for `device`, each with a small distinct body.
pub fn chain(device: DeviceId, n: u64) -> Vec<Envelope> {
    let mut out: Vec<Envelope> = Vec::new();
    for i in 1..=n {
        let prev = out.last().map(|e| e.cid);
        out.push(opaque(device, i, prev, vec![], format!("{device}-{i}").as_bytes()));
    }
    out
}

// ---------------------------------------------------------------------------------------------- replica client

#[derive(Debug, Clone, Default)]
pub struct HttpOpts {
    /// Push at most this many changes (an interrupted push).
    pub max_push: Option<usize>,
    /// Shuffle the pushed changes with this seed (out-of-order arrival at the relay).
    pub shuffle: Option<u64>,
    /// Push everything twice.
    pub duplicate: bool,
    /// Pull page size (`limit`).
    pub page_limit: Option<usize>,
    /// Read at most this many pull pages (an interrupted pull).
    pub max_pages: Option<usize>,
}

pub fn snapshot_body(r: &Replica) -> Value {
    let snap = r.snapshot();
    let body = base64_encode(canonical_json(&snap.to_json()).as_bytes());
    let sha: String = Sha256::digest(body.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    json!({ "covers": summary_to_json(&snap.covers()), "enc": "json-v1", "body": body, "sha256": sha })
}

pub fn fetch_snapshot(c: &Client, id: i64) -> Snapshot {
    let (s, v) = c.get(&format!("/v1/snapshots/{id}"));
    assert_eq!(s, 200, "{v}");
    let bytes = base64_decode(v["body"].as_str().unwrap()).unwrap();
    Snapshot::from_json(&serde_json::from_slice(&bytes).unwrap()).expect("snapshot")
}

/// One replica's exchange with the relay over HTTP, as `transport::sync_relay` does in memory: push what the
/// relay's summary lacks (a snapshot first if needed), join snapshots it does not cover, then pull pages.
pub fn sync_http(r: &mut Replica, c: &Client, pt: u64, o: &HttpOpts) -> usize {
    let (s, sv) = c.get("/v1/summary");
    assert_eq!(s, 200, "{sv}");
    let relay = summary_from_json(&sv["chains"]).unwrap();
    let m = r.missing_for(&relay);
    if m.needs_snapshot {
        let (s, v) = c.put("/v1/snapshots", &snapshot_body(r));
        assert_eq!(s, 200, "{v}");
    }
    let mut envs = m.changes;
    if let Some(seed) = o.shuffle {
        Mix(seed).shuffle(&mut envs);
    }
    if let Some(n) = o.max_push {
        envs.truncate(n);
    }
    if o.duplicate {
        let copy = envs.clone();
        envs.extend(copy);
    }
    // Batches of at most 200 changes and about 3 MiB (§14: ≤ 200, ≤ 4 MiB).
    let mut batch: Vec<Envelope> = Vec::new();
    let mut bytes = 0;
    for e in envs {
        let n = e.to_line().len();
        if !batch.is_empty() && (batch.len() == 200 || bytes + n > 3 << 20) {
            c.push_ok(&batch);
            batch.clear();
            bytes = 0;
        }
        bytes += n;
        batch.push(e);
    }
    if !batch.is_empty() {
        c.push_ok(&batch);
    }
    let mut delivered = 0;
    let (_, sv) = c.get("/v1/summary");
    for snap in sv["snapshots"].as_array().unwrap() {
        let covers = summary_from_json(&snap["covers"]).unwrap();
        let known = covers.values().flatten().all(|(_, cid)| r.index().contains(cid));
        if !known {
            let s = fetch_snapshot(c, snap["id"].as_i64().unwrap());
            delivered += r.join(&s, pt).expect("closed snapshot");
        }
    }
    let have = r.summary();
    let limit = o.page_limit.unwrap_or(1000);
    let mut page = Value::Null;
    let mut pages = 0;
    loop {
        if o.max_pages.is_some_and(|m| pages >= m) {
            break;
        }
        let (s, v) = c.post("/v1/pull", &json!({ "have": summary_to_json(&have), "page": page, "limit": limit }));
        assert_eq!(s, 200, "{v}");
        pages += 1;
        let envs: Vec<Envelope> = v["changes"].as_array().unwrap().iter().map(|e| Envelope::from_json(e).unwrap()).collect();
        delivered += r.receive(envs, pt).delivered;
        if v["page"].is_null() {
            break;
        }
        page = v["page"].clone();
    }
    delivered
}
