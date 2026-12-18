//! A black-box conformance suite for Stow sync relays (`docs/spec.md` §13). Every test talks to a
//! relay over its base URL only; how the relay is started, paired and restarted is a [`Launcher`]'s business, and
//! what a launcher cannot do is a missing [`Cap`], which skips the test loudly (see [`need`]).
//!
//! `STOW_CONFORMANCE_TARGET` picks the launcher: `rust` (default; `crates/relay`'s binary, see `launch::rust`) or `cmd`
//! (any command that prints a JSON handshake line, see `launch::cmd`).

pub mod launch;
pub mod proc;

use std::collections::BTreeSet;
use std::io::Write;
use std::net::TcpStream;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use stow_todo::causal::{Summary, summary_from_json, summary_to_json};
use stow_todo::change::{Cid, Dep, Envelope, base64_decode, base64_encode};
use stow_todo::hlc::{DeviceId, Stamp};
use stow_todo::register::canonical_json;
use stow_todo::replica::Replica;
use stow_todo::snapshot::Snapshot;
use stow_todo::transport::Mix;

// ---------------------------------------------------------------------------------------------- launchers

/// What a target can do beyond the HTTP and WebSocket API every relay serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cap {
    /// Stop and start again on the same stored state and the same URL (a clean shutdown).
    Restart,
    /// Kill the process (no shutdown) and start again on the same state and URL.
    KillRestart,
    /// Honours the `STOW_RELAY_TEST_*` limit overrides (`crates/relay/README.md`, "Test-only limit overrides").
    Limits,
    /// Exposes an operator API: `GET /v1/admin/devices`, `DELETE /v1/admin/devices/{token id}` with an admin token.
    Admin,
    /// Sends WebSocket pings and closes a socket that stays silent past `ws_idle`.
    WsServerIdle,
    /// Drops all in-memory state without losing stored state (a Durable Object eviction).
    Evict,
    /// Answers every error with the JSON envelope, a wrong method and a non-integer path id included (§13.2). The
    /// Rust relay lacks it (axum's own rejections); the client never sends either request.
    JsonErrorsEverywhere,
    /// Sign-in (only a relay on Cloudflare Durable Objects, not in this repository, has it): the launcher runs a whole
    /// browser sign-in for a named test identity against a fake Google and yields the login code ([`Instance::login`]).
    /// A relay without it answers 404 to the sign-in routes.
    Login,
}

impl Cap {
    pub fn name(self) -> &'static str {
        match self {
            Cap::Restart => "restart",
            Cap::KillRestart => "kill_restart",
            Cap::Limits => "limits",
            Cap::Admin => "admin",
            Cap::WsServerIdle => "ws_server_idle",
            Cap::Evict => "evict",
            Cap::JsonErrorsEverywhere => "json_errors_everywhere",
            Cap::Login => "login",
        }
    }

    pub fn parse(s: &str) -> Option<Cap> {
        Cap::ALL.iter().copied().find(|c| c.name() == s)
    }

    pub const ALL: [Cap; 8] = [Cap::Restart, Cap::KillRestart, Cap::Limits, Cap::Admin, Cap::WsServerIdle, Cap::Evict, Cap::JsonErrorsEverywhere, Cap::Login];
}

pub type Caps = BTreeSet<Cap>;

/// Limit overrides by short name (`RATE_PER_SEC`, …); a launcher passes them as `STOW_RELAY_TEST_<name>`.
pub type Limits = Vec<(String, String)>;

/// Starts relays.
pub trait Launcher: Send + Sync {
    fn name(&self) -> &str;
    fn caps(&self) -> &Caps;
    /// A fresh relay with an empty store, on loopback. `limits` is empty when the target lacks [`Cap::Limits`].
    fn start(&self, limits: &Limits) -> Box<dyn Instance>;
}

/// One running relay.
pub trait Instance: Send {
    fn url(&self) -> String;
    /// A fresh one-time pairing code for this relay's (only) space.
    fn pairing_code(&self) -> String;
    /// The operator token for `/v1/admin/*` ([`Cap::Admin`]).
    fn admin_token(&self) -> Option<String>;
    /// [`Cap::Restart`] (`hard == false`) or [`Cap::KillRestart`] (`hard == true`); the URL stays the same.
    fn restart(&mut self, hard: bool);
    /// [`Cap::Evict`].
    fn evict(&mut self);
    /// [`Cap::Login`]: a whole browser sign-in of the test identity `identity` (its address is `<identity>@example.com`)
    /// for `purpose` (`login` or `manage`), as a client app runs it. The fields of the app's callback (`code` and `email`,
    /// or `error`) and the PKCE `verifier` the app would hold.
    fn login(&self, _identity: &str, _purpose: &str) -> Value {
        panic!("the target has no login capability")
    }
}

/// The launcher `STOW_CONFORMANCE_TARGET` names.
pub fn target() -> &'static dyn Launcher {
    static T: OnceLock<Box<dyn Launcher>> = OnceLock::new();
    T.get_or_init(|| {
        let name = std::env::var("STOW_CONFORMANCE_TARGET").unwrap_or_else(|_| "rust".into());
        let t: Box<dyn Launcher> = match name.as_str() {
            "rust" => Box::new(launch::rust::RustLauncher::new()),
            "cmd" => Box::new(launch::cmd::CmdLauncher::from_env()),
            other => panic!("STOW_CONFORMANCE_TARGET={other}: expected rust or cmd"),
        };
        let missing: Vec<&str> = Cap::ALL.iter().filter(|c| !t.caps().contains(c)).map(|c| c.name()).collect();
        loud(&format!("CONFORMANCE target {} lacks: {}", t.name(), if missing.is_empty() { "nothing".into() } else { missing.join(", ") }));
        t
    })
    .as_ref()
}

/// Written straight to the process's stderr, past libtest's capture (which only takes `print!` and `eprint!`).
pub fn loud(line: &str) {
    let mut e = std::io::stderr().lock();
    let _ = writeln!(e, "{line}");
}

fn test_name() -> String {
    std::thread::current().name().unwrap_or("?").to_string()
}

/// Whether the target has `cap`; logs a loud skip when it does not (the test then returns).
pub fn need(cap: Cap) -> bool {
    let ok = target().caps().contains(&cap);
    if !ok {
        loud(&format!("CONFORMANCE SKIP {} on target {}: lacks capability `{}`", test_name(), target().name(), cap.name()));
    }
    ok
}

/// Limits every relay of the suite gets, so a fast suite is not rate limited (the rate tests set their own).
const FAST: [(&str, &str); 4] = [("RATE_PER_SEC", "100000"), ("RATE_BURST", "100000"), ("PAIRING_PER_SEC", "100000"), ("PAIRING_BURST", "100000")];

/// A relay under test.
pub struct Relay {
    pub inst: Box<dyn Instance>,
}

impl Relay {
    /// A fresh relay with the suite's default (fast) limits.
    pub fn start() -> Relay {
        Relay::start_inner(&[])
    }

    /// A fresh relay with these limit overrides; `None` (and a loud skip) when the target lacks [`Cap::Limits`].
    pub fn start_with(limits: &[(&str, &str)]) -> Option<Relay> {
        if !need(Cap::Limits) {
            return None;
        }
        Some(Relay::start_inner(limits))
    }

    fn start_inner(extra: &[(&str, &str)]) -> Relay {
        let t = target();
        let mut limits: Limits = Vec::new();
        if t.caps().contains(&Cap::Limits) {
            for (k, v) in FAST.iter().chain(extra.iter()) {
                limits.retain(|(n, _)| n != k);
                limits.push((k.to_string(), v.to_string()));
            }
        }
        Relay { inst: t.start(&limits) }
    }

    pub fn url(&self) -> String {
        self.inst.url()
    }

    pub fn anon(&self) -> Client {
        Client::new(&self.url(), None)
    }

    pub fn client(&self, token: &str) -> Client {
        Client::new(&self.url(), Some(token))
    }

    /// The operator client ([`Cap::Admin`]).
    pub fn admin(&self) -> Client {
        Client::new(&self.url(), Some(&self.inst.admin_token().expect("the target has an admin token")))
    }

    /// Pairs a device: a pairing code from the launcher, then `POST /v1/devices`. Returns the client and `token_id`.
    pub fn pair(&self, device: &str, name: &str) -> (Client, i64) {
        let code = self.inst.pairing_code();
        let (s, v) = self.anon().post("/v1/devices", &json!({ "pairing_code": code, "device_id": device, "name": name, "client_version": "0.1.0" }));
        assert_eq!(s, 200, "pairing: {v}");
        let token = v["device_token"].as_str().expect("device_token");
        (self.client(token), v["token_id"].as_i64().expect("token_id is an integer"))
    }

    /// A browser sign-in ([`Cap::Login`]; the caller checks it): the callback's fields and the verifier.
    pub fn sign_in(&self, identity: &str, purpose: &str) -> Value {
        self.inst.login(identity, purpose)
    }

    /// `POST /v1/login` with a sign-in's code and verifier, for this device.
    pub fn login_with(&self, flow: &Value, device: &str, name: &str) -> (u16, Value) {
        let code = flow["code"].as_str().unwrap_or_else(|| panic!("the sign-in yielded no code: {flow}"));
        let verifier = flow["verifier"].as_str().expect("verifier");
        self.anon().post("/v1/login", &json!({ "login_code": code, "verifier": verifier, "device_id": device, "name": name, "client_version": "0.1.0" }))
    }

    /// Signs `identity` in on a device: the client of its device token and the login reply.
    pub fn login(&self, identity: &str, device: &str, name: &str) -> (Client, Value) {
        let flow = self.sign_in(identity, "login");
        let (s, v) = self.login_with(&flow, device, name);
        assert_eq!(s, 200, "login of {identity}: {v}");
        (self.client(v["device_token"].as_str().expect("device_token")), v)
    }

    /// Restarts (same URL). The caller checks the capability first.
    pub fn restart(&mut self, hard: bool) {
        self.inst.restart(hard);
    }
}

// ---------------------------------------------------------------------------------------------- HTTP client

pub struct Client {
    pub base: String,
    pub token: Option<String>,
    agent: ureq::Agent,
}

pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(60))).build().into()
}

impl Client {
    pub fn new(base: &str, token: Option<&str>) -> Client {
        Client { base: base.to_string(), token: token.map(str::to_string), agent: agent() }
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
        self.put_raw(path, body.to_string())
    }

    pub fn put_raw(&self, path: &str, body: String) -> (u16, Value) {
        Client::finish(self.auth(self.agent.put(&format!("{}{path}", self.base))).header("Content-Type", "application/json").send(body))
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

    pub fn snapshots(&self) -> Vec<Value> {
        let (s, v) = self.get("/v1/summary");
        assert_eq!(s, 200, "{v}");
        v["snapshots"].as_array().expect("snapshots").clone()
    }

    pub fn status(&self) -> Value {
        let (s, v) = self.get("/v1/status");
        assert_eq!(s, 200, "{v}");
        v
    }

    pub fn pull_page(&self, have: &Summary, page: &Value, limit: Option<usize>) -> (Vec<Envelope>, Value) {
        let mut body = json!({ "have": summary_to_json(have), "page": page });
        if let Some(l) = limit {
            body["limit"] = json!(l);
        }
        let (s, v) = self.post("/v1/pull", &body);
        assert_eq!(s, 200, "{v}");
        let envs = v["changes"].as_array().unwrap().iter().map(|e| Envelope::from_json(e).expect("the relay returns valid envelopes")).collect();
        (envs, v["page"].clone())
    }

    /// Every page of a pull against `have`, and how many pages that took. A full last page may say there is no
    /// more or carry a token that leads to one empty page (both are accepted, README); an empty page always ends.
    pub fn pull_all(&self, have: &Summary, limit: usize) -> (Vec<Envelope>, usize) {
        let mut page = Value::Null;
        let mut out = Vec::new();
        let mut pages = 0;
        loop {
            let (envs, next) = self.pull_page(have, &page, Some(limit));
            pages += 1;
            assert!(!envs.is_empty() || next.is_null(), "an empty page ends the pull: {next}");
            out.extend(envs);
            if next.is_null() {
                return (out, pages);
            }
            assert!(next.is_string(), "a page token is a string: {next}");
            page = next;
        }
    }
}

/// Host and port of a base URL `http://host:port`.
pub fn host_port(url: &str) -> String {
    url.trim_start_matches("http://").trim_end_matches('/').to_string()
}

/// A raw HTTP/1.1 request: `head` is the request line and headers (each ending in CRLF) without `Host` and
/// `Connection`. Returns the status (0 when there was no reply) and the body text.
pub fn raw_http(url: &str, head: &str, body: &[u8]) -> (u16, String) {
    use std::io::Read;
    let hp = host_port(url);
    let mut s = TcpStream::connect(&hp).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let _ = s.write_all(format!("{head}Host: {hp}\r\nConnection: close\r\n\r\n").as_bytes());
    let _ = s.write_all(body);
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default();
    (status, body)
}

/// Asserts the error envelope: `{error: {code, message}, server_time}` and nothing else.
pub fn assert_error(status: u16, v: &Value, want_status: u16, want_code: &str) {
    assert_eq!(status, want_status, "{v}");
    let o = v.as_object().unwrap_or_else(|| panic!("an error is a JSON object: {v}"));
    assert_eq!(o.keys().map(String::as_str).collect::<BTreeSet<_>>(), BTreeSet::from(["error", "server_time"]), "{v}");
    let e = v["error"].as_object().unwrap_or_else(|| panic!("`error` is an object: {v}"));
    assert_eq!(e.keys().map(String::as_str).collect::<BTreeSet<_>>(), BTreeSet::from(["code", "message"]), "{v}");
    assert_eq!(v["error"]["code"], want_code, "{v}");
    assert!(v["error"]["message"].as_str().is_some_and(|m| !m.is_empty()), "{v}");
    assert_instant(&v["server_time"]);
}

/// `2026-11-16T10:00:00.000Z`.
pub fn assert_instant(v: &Value) {
    let s = v.as_str().unwrap_or_else(|| panic!("an instant is a string: {v}"));
    let b = s.as_bytes();
    let ok = b.len() == 24
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            10 => *c == b'T',
            13 | 16 => *c == b':',
            19 => *c == b'.',
            23 => *c == b'Z',
            _ => c.is_ascii_digit(),
        });
    assert!(ok, "not an instant: {s}");
}

pub fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------------------------- WebSocket

pub type Ws = tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

pub fn ws_url(url: &str) -> String {
    format!("{}/v1/ws", url.replacen("http://", "ws://", 1))
}

/// Opens `/v1/ws` with a token; `Err` with the HTTP status when the upgrade is refused.
pub fn ws_try(url: &str, token: Option<&str>) -> Result<Ws, u16> {
    use tungstenite::client::IntoClientRequest;
    let mut req = ws_url(url).into_client_request().unwrap();
    if let Some(t) = token {
        req.headers_mut().insert("Authorization", format!("Bearer {t}").parse().unwrap());
    }
    match tungstenite::connect(req) {
        Ok((ws, _)) => {
            if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
                s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
            }
            Ok(ws)
        }
        Err(tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
        Err(e) => panic!("websocket connect: {e}"),
    }
}

pub fn ws_connect(url: &str, token: &str) -> Ws {
    ws_try(url, Some(token)).expect("websocket upgrade")
}

#[derive(Debug, PartialEq, Eq)]
pub enum WsEvent {
    Poke,
    Closed,
    Quiet,
}

/// The next poke or close within `wait` (tungstenite answers pings while reading); `Quiet` when none. A close
/// frame or a dropped connection is `Closed`; any other read error (a protocol violation by the relay) panics. The
/// text `pong`, the answer to a client's text `ping`, is skipped; any other text but the poke panics.
pub fn ws_next(ws: &mut Ws, wait: Duration) -> WsEvent {
    let end = Instant::now() + wait;
    while Instant::now() < end {
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) if t.as_str() == "pong" => {}
            Ok(tungstenite::Message::Text(t)) => {
                assert_eq!(t.as_str(), r#"{"type":"poke"}"#, "the only server message is a poke");
                return WsEvent::Poke;
            }
            Ok(tungstenite::Message::Close(_)) => return WsEvent::Closed,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            // The relay closed (a close frame already read, or the connection dropped without one).
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => return WsEvent::Closed,
            Err(tungstenite::Error::Protocol(tungstenite::error::ProtocolError::ResetWithoutClosingHandshake)) => return WsEvent::Closed,
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof) =>
            {
                return WsEvent::Closed;
            }
            // Anything else is a broken frame or message from the relay, not a close.
            Err(e) => panic!("the WebSocket read failed (not a close): {e}"),
        }
    }
    WsEvent::Quiet
}

/// Waits for the text `pong` within `wait` (true), skipping pokes; false when none came or the socket closed.
pub fn ws_pong(ws: &mut Ws, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    while Instant::now() < end {
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) if t.as_str() == "pong" => return true,
            Ok(tungstenite::Message::Text(t)) => assert_eq!(t.as_str(), r#"{"type":"poke"}"#, "the only server messages are a poke and a pong"),
            Ok(tungstenite::Message::Close(_)) => return false,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Waits until the socket closes (true) or `wait` passes (false), ignoring pokes.
pub fn ws_closes(ws: &mut Ws, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if ws_next(ws, end.saturating_duration_since(Instant::now())) == WsEvent::Closed {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------------------------- envelopes

pub fn dev(n: u64) -> DeviceId {
    DeviceId::new(n).unwrap()
}

/// A valid envelope with an opaque body (`enc` is not `json-v1`; a relay must not care).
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
    chain_from(device, 1, None, n, "")
}

/// `n` envelopes of `device` from `dseq` `first` after `prev`; bodies carry `tag`.
pub fn chain_from(device: DeviceId, first: u64, prev: Option<Cid>, n: u64, tag: &str) -> Vec<Envelope> {
    let mut out: Vec<Envelope> = Vec::new();
    let mut prev = prev;
    for i in first..first + n {
        let e = opaque(device, i, prev, vec![], format!("{device}-{i}{tag}").as_bytes());
        prev = Some(e.cid);
        out.push(e);
    }
    out
}

/// A summary with one tip.
pub fn tip(e: &Envelope) -> Summary {
    let mut s = Summary::new();
    s.entry(e.device).or_default().insert((e.dseq, e.cid));
    s
}

/// A `PUT /v1/snapshots` body over arbitrary bytes, with these `covers`.
pub fn snapshot_json(covers: &Value, bytes: &[u8]) -> Value {
    let body = base64_encode(bytes);
    let sha = sha_hex(body.as_bytes());
    json!({ "covers": covers, "enc": "json-v1", "body": body, "sha256": sha })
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
    let sha = sha_hex(body.as_bytes());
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
        let (envs, next) = c.pull_page(&have, &page, Some(limit));
        pages += 1;
        delivered += r.receive(envs, pt).delivered;
        if next.is_null() {
            break;
        }
        page = next;
    }
    delivered
}
