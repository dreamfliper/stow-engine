//! HTTP and WebSocket endpoints (`docs/spec.md` §13.2-§13.4).
//!
//! The relay is a store-and-forward peer: it checks envelope shape, `cid` and sizes, stores what it is given
//! and returns what a caller's summary lacks. It never decodes a body, orders nothing and decides nothing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use stow_engine::causal::{summary_from_json, summary_to_json};
use stow_engine::change::{ENVELOPE_V, Envelope};
use stow_engine::hlc::DeviceId;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, watch};

use crate::config::{Config, PlainHttp};
use crate::db::{Db, PERSONAL_ACCOUNT, Redeem, TokenRow, page_from_string, page_to_string};
use crate::lan::{host_of_authority, plain_http_allowed};
use crate::util::{ct_eq, hex, instant, now_ms, parse_hex32, sha256};

/// The oldest client version this relay serves (§16 item 4).
pub const MIN_CLIENT: &str = "0.1.0";

/// What WebSocket connections listen to.
#[derive(Debug, Clone)]
pub enum Event {
    /// Something was stored by `origin` (a token id); everyone else of the account gets a poke.
    Poke { account: i64, origin: i64 },
    /// A token was revoked: its connections close.
    Revoked { token_id: i64 },
    /// A token opened a connection: its older connections close (one WebSocket per device, §14).
    Opened { token_id: i64, conn: u64 },
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

pub struct AppState {
    pub db: Arc<Mutex<Db>>,
    pub cfg: Arc<Config>,
    pub relay_id: String,
    admin_hash: [u8; 32],
    pub events: broadcast::Sender<Event>,
    buckets: Mutex<HashMap<String, Bucket>>,
    touched: Mutex<HashMap<i64, Instant>>,
    shutdown: watch::Receiver<bool>,
    conns: AtomicU64,
}

impl AppState {
    pub fn new(db: Db, cfg: Config, admin_token: &str, shutdown: watch::Receiver<bool>) -> AppState {
        let relay_id = db.relay_id.clone();
        AppState {
            db: Arc::new(Mutex::new(db)),
            cfg: Arc::new(cfg),
            relay_id,
            admin_hash: sha256(admin_token.as_bytes()),
            events: broadcast::channel(256).0,
            buckets: Mutex::new(HashMap::new()),
            touched: Mutex::new(HashMap::new()),
            shutdown,
            conns: AtomicU64::new(0),
        }
    }

    /// Runs `f` on the database on a blocking thread.
    async fn with_db<T: Send + 'static>(&self, f: impl FnOnce(&mut Db) -> Result<T, ApiError> + Send + 'static) -> Result<T, ApiError> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let mut g = db.lock().unwrap_or_else(|p| p.into_inner());
            f(&mut g)
        })
        .await
        .map_err(|e| ApiError::internal(format!("database task failed: {e}")))?
    }

    /// Token bucket: `per_sec` refill, `burst` capacity.
    fn allow(&self, key: &str, per_sec: f64, burst: f64) -> bool {
        let mut map = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let b = map.entry(key.to_string()).or_insert(Bucket { tokens: burst, at: now });
        b.tokens = (b.tokens + now.duration_since(b.at).as_secs_f64() * per_sec).min(burst);
        b.at = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

type Shared = Arc<AppState>;

// ---------------------------------------------------------------------------------------------- errors

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
        ApiError { status, code, message: message.into() }
    }
    fn auth() -> ApiError {
        ApiError::new(StatusCode::UNAUTHORIZED, "AUTH", "A valid device token is required.")
    }
    fn bad(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::BAD_REQUEST, "BAD_REQUEST", message)
    }
    fn too_large(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "PAYLOAD_TOO_LARGE", message)
    }
    fn rate() -> ApiError {
        ApiError::new(StatusCode::TOO_MANY_REQUESTS, "RATE_LIMITED", "Too many requests.")
    }
    fn not_found() -> ApiError {
        ApiError::new(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.")
    }
    fn not_this_device() -> ApiError {
        ApiError::new(StatusCode::FORBIDDEN, "NOT_THIS_DEVICE", "A device token can revoke only itself; removing another device needs a fresh sign-in or the operator.")
    }
    fn internal(message: impl Into<String>) -> ApiError {
        let message = message.into();
        tracing::error!(%message, "internal error");
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", "Internal error.")
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> ApiError {
        ApiError::internal(e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": { "code": self.code, "message": self.message }, "server_time": instant(now_ms()) });
        (self.status, [(header::CONTENT_TYPE, "application/json")], body.to_string()).into_response()
    }
}

type ApiResult = Result<Response, ApiError>;

/// A JSON reply with `server_time` and, for authenticated callers, `relay_id`.
fn reply(mut v: Value, relay_id: Option<&str>) -> Response {
    if let Value::Object(m) = &mut v {
        m.insert("server_time".into(), Value::String(instant(now_ms())));
        if let Some(id) = relay_id {
            m.insert("relay_id".into(), Value::String(id.to_string()));
        }
    }
    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

// ---------------------------------------------------------------------------------------------- helpers

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let t = v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer "))?.trim();
    (!t.is_empty() && t.len() <= 256).then_some(t)
}

/// Authenticates a device token, applies its rate limit, and records `last_seen_at` (at most once a minute).
async fn device(st: &Shared, headers: &HeaderMap) -> Result<TokenRow, ApiError> {
    let token = bearer(headers).ok_or_else(ApiError::auth)?.to_string();
    let row = st.with_db(move |db| Ok(db.authenticate(&token)?)).await?.ok_or_else(ApiError::auth)?;
    let l = &st.cfg.limits;
    if !st.allow(&format!("t{}", row.id), l.rate_per_sec, l.rate_burst) {
        return Err(ApiError::rate());
    }
    let stale = {
        let mut t = st.touched.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let stale = t.get(&row.id).is_none_or(|at| now.duration_since(*at).as_secs() >= 60);
        if stale {
            t.insert(row.id, now);
        }
        stale
    };
    if stale {
        let id = row.id;
        st.with_db(move |db| Ok(db.touch(id)?)).await?;
    }
    Ok(row)
}

fn admin(st: &Shared, headers: &HeaderMap) -> Result<(), ApiError> {
    let token = bearer(headers).ok_or_else(ApiError::auth)?;
    if !ct_eq(&sha256(token.as_bytes()), &st.admin_hash) {
        return Err(ApiError::auth());
    }
    let l = &st.cfg.limits;
    if !st.allow("admin", l.rate_per_sec, l.rate_burst) {
        return Err(ApiError::rate());
    }
    Ok(())
}

/// Reads a JSON request body of at most `limit` bytes. A body up to 8 MiB over the limit is read to its end
/// and discarded before the 413 goes out, so the client sees the error instead of a broken pipe (replying
/// while the client is still sending makes the connection close mid-upload). Anything larger is cut off.
/// At most `limit` bytes are ever buffered: the excess is discarded frame by frame, not collected.
async fn read_json(headers: &HeaderMap, mut body: Body, limit: usize) -> Result<Value, ApiError> {
    use axum::body::HttpBody;
    let too_large = || ApiError::too_large(format!("The request is larger than {limit} bytes."));
    let drain = limit + (8 << 20);
    let declared = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > drain) {
        return Err(too_large());
    }
    let mut buf: Vec<u8> = Vec::with_capacity(declared.unwrap_or(0).min(limit));
    let mut seen = 0usize;
    while let Some(frame) = std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx)).await {
        let frame = frame.map_err(|_| ApiError::bad("The request body could not be read."))?;
        let Ok(data) = frame.into_data() else { continue };
        seen += data.len();
        if seen > drain {
            return Err(too_large());
        }
        if seen <= limit {
            buf.extend_from_slice(&data);
        }
    }
    if seen > limit {
        return Err(too_large());
    }
    serde_json::from_slice(&buf).map_err(|e| ApiError::bad(format!("The body is not JSON: {e}")))
}

fn object(v: &Value) -> Result<&Map<String, Value>, ApiError> {
    v.as_object().ok_or_else(|| ApiError::bad("The body must be a JSON object."))
}

fn str_in<'a>(o: &'a Map<String, Value>, k: &str, max: usize) -> Result<&'a str, ApiError> {
    o.get(k)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= max)
        .ok_or_else(|| ApiError::bad(format!("`{k}` must be a string of 1-{max} bytes.")))
}

fn enc_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| (0x20..0x7f).contains(&b))
}

// ---------------------------------------------------------------------------------------------- LAN rule

/// The LAN rule: plain HTTP is served only to LAN host names, unless a TLS-terminating proxy says the request
/// arrived over HTTPS.
async fn lan_rule(State(st): State<Shared>, req: Request, next: Next) -> Response {
    if st.cfg.plain_http == PlainHttp::Lan {
        let h = req.headers();
        let proxied_tls = h
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').next().is_some_and(|p| p.trim().eq_ignore_ascii_case("https")));
        let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).map(host_of_authority).unwrap_or("");
        if !proxied_tls && !plain_http_allowed(host) {
            return ApiError::new(
                StatusCode::UPGRADE_REQUIRED,
                "HTTPS_REQUIRED",
                "Plain HTTP is served only to LAN hosts (private, link-local or .local); use HTTPS.",
            )
            .into_response();
        }
    }
    next.run(req).await
}

// ---------------------------------------------------------------------------------------------- router

pub fn router(st: Shared) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/status", get(status))
        .route("/v1/devices", post(register).get(list_devices))
        .route("/v1/devices/{token_id}", delete(revoke_device))
        .route("/v1/summary", get(summary))
        .route("/v1/pull", post(pull))
        .route("/v1/push", post(push))
        .route("/v1/snapshots", put(put_snapshot))
        .route("/v1/snapshots/{id}", get(get_snapshot))
        .route("/v1/compact", post(compact))
        .route("/v1/state-hash", post(state_hash))
        .route("/v1/ws", get(ws))
        .route("/v1/admin/pairing-codes", post(admin_pairing_code))
        .route("/v1/admin/devices", get(admin_devices))
        .route("/v1/admin/devices/{token_id}", delete(admin_revoke))
        .fallback(|| async { ApiError::not_found() })
        .layer(middleware::from_fn_with_state(st.clone(), lan_rule))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(st)
}

// ---------------------------------------------------------------------------------------------- handlers

/// Liveness for the container: the process answers and the database opens a read.
async fn healthz(State(st): State<Shared>) -> ApiResult {
    let ok = st.with_db(|db| Ok(db.ping())).await?;
    if !ok {
        return Err(ApiError::internal("database ping failed"));
    }
    Ok(reply(json!({ "ok": true }), None))
}

/// Without a token: only `server_time` (§13.2). With one: limits, usage and the soft-quota warning.
async fn status(State(st): State<Shared>, headers: HeaderMap) -> ApiResult {
    if bearer(&headers).is_none() {
        return Ok(reply(json!({}), None));
    }
    device(&st, &headers).await?;
    let usage = st.with_db(|db| Ok(db.usage_bytes()?)).await?;
    let l = &st.cfg.limits;
    Ok(reply(
        json!({
            "min_client": MIN_CLIENT,
            "limits": {
                "body_bytes": l.body_bytes, "deps": stow_engine::change::MAX_DEPS,
                "push_changes": l.push_changes, "push_bytes": l.push_bytes,
                "pull_changes": l.pull_changes, "pull_bytes": l.pull_bytes,
                "snapshot_bytes": l.snapshot_bytes, "rate_per_sec": l.rate_per_sec, "rate_burst": l.rate_burst,
                "ws_ping_secs": l.ws_ping.as_secs_f64(), "ws_idle_secs": l.ws_idle.as_secs_f64(),
            },
            "usage_bytes": usage,
            "quota_bytes": l.quota_bytes,
            "quota_warning": usage > l.quota_bytes,
        }),
        Some(&st.relay_id),
    ))
}

/// `POST /v1/devices`: redeem a pairing code for a device token (§13.3).
async fn register(State(st): State<Shared>, headers: HeaderMap, body: Body) -> ApiResult {
    let l = &st.cfg.limits;
    if !st.allow("pairing", l.pairing_per_sec, l.pairing_burst) {
        return Err(ApiError::rate());
    }
    let v = read_json(&headers, body, 16 << 10).await?;
    let o = object(&v)?;
    let code = str_in(o, "pairing_code", 64)?.to_string();
    let device_id = str_in(o, "device_id", 16)?.to_string();
    if DeviceId::parse(&device_id).is_none_or(|d| d.is_derived()) {
        return Err(ApiError::bad("`device_id` must be 16 lowercase hex digits, not the reserved id."));
    }
    let name = str_in(o, "name", 200)?.to_string();
    let client_version = match o.get("client_version") {
        None | Some(Value::Null) => None,
        Some(_) => Some(str_in(o, "client_version", 64)?.to_string()),
    };
    let r = st.with_db(move |db| Ok(db.redeem(&code, &device_id, &name, client_version.as_deref())?)).await?;
    match r {
        Redeem::Invalid => Err(ApiError::new(StatusCode::FORBIDDEN, "PAIRING_INVALID", "The pairing code is unknown, used or expired.")),
        Redeem::Ok { token, token_id, account_id } => {
            tracing::info!(token_id, "device paired");
            Ok(reply(json!({ "device_token": token, "token_id": token_id, "account_id": account_id }), Some(&st.relay_id)))
        }
    }
}

async fn list_devices(State(st): State<Shared>, headers: HeaderMap) -> ApiResult {
    let me = device(&st, &headers).await?;
    let (account, my_id) = (me.account_id, me.id);
    let mut list = st.with_db(move |db| Ok(db.list_devices(account)?)).await?;
    for d in &mut list {
        let current = d["token_id"].as_i64() == Some(my_id);
        d["current"] = Value::Bool(current);
    }
    Ok(reply(json!({ "devices": list }), Some(&st.relay_id)))
}

async fn do_revoke(st: &Shared, account: i64, token_id: i64) -> ApiResult {
    let r = st.with_db(move |db| Ok(db.revoke(account, token_id)?)).await?;
    match r {
        None => Err(ApiError::not_found()),
        Some(newly) => {
            if newly {
                tracing::info!(token_id, "token revoked");
                let _ = st.events.send(Event::Revoked { token_id });
            }
            Ok(reply(json!({ "revoked": true }), Some(&st.relay_id)))
        }
    }
}

/// `DELETE /v1/devices/{token id}`: a device revokes its own token (Disconnect). Any other id, known or not, is
/// 403 `NOT_THIS_DEVICE`: a stolen token must not be able to cut the account's other devices off. Another device's
/// token is revoked by the operator (`DELETE /v1/admin/devices/{token id}`) or, on a relay with sign-in, through
/// the gated route that needs a fresh sign-in. The data-side removal is the
/// `retire` op.
async fn revoke_device(State(st): State<Shared>, headers: HeaderMap, Path(token_id): Path<i64>) -> ApiResult {
    let me = device(&st, &headers).await?;
    if token_id != me.id {
        return Err(ApiError::not_this_device());
    }
    do_revoke(&st, me.account_id, token_id).await
}

async fn summary(State(st): State<Shared>, headers: HeaderMap) -> ApiResult {
    device(&st, &headers).await?;
    let (chains, snaps) = st.with_db(|db| Ok((summary_to_json(&db.summary()), db.list_snapshots()?))).await?;
    let snapshots: Vec<Value> = snaps
        .into_iter()
        .map(|s| {
            json!({
                "id": s.id, "covers": serde_json::from_str::<Value>(&s.covers).unwrap_or(Value::Null),
                "enc": s.enc, "size": s.size, "sha256": s.sha256, "by": s.by, "created_at": s.created_at,
            })
        })
        .collect();
    Ok(reply(json!({ "chains": chains, "snapshots": snapshots }), Some(&st.relay_id)))
}

/// `POST /v1/pull`: set difference against the caller's tips, paged in `(device, dseq, cid)` order.
async fn pull(State(st): State<Shared>, headers: HeaderMap, body: Body) -> ApiResult {
    device(&st, &headers).await?;
    let v = read_json(&headers, body, 4 << 20).await?;
    let o = object(&v)?;
    let have = summary_from_json(o.get("have").unwrap_or(&Value::Array(vec![])))
        .ok_or_else(|| ApiError::bad("`have` must be a list of [device, dseq, cid]."))?;
    let after = match o.get("page") {
        None | Some(Value::Null) => None,
        Some(p) => Some(p.as_str().and_then(page_from_string).ok_or_else(|| ApiError::bad("`page` is not a page token."))?),
    };
    let max = st.cfg.limits.pull_changes;
    let limit = match o.get("limit") {
        None | Some(Value::Null) => max,
        Some(n) => n.as_u64().filter(|n| *n >= 1).ok_or_else(|| ApiError::bad("`limit` must be a positive integer."))?.min(max as u64) as usize,
    };
    let max_bytes = st.cfg.limits.pull_bytes;
    let (lines, next) = st.with_db(move |db| Ok(db.pull(&have, after, limit, max_bytes)?)).await?;
    // The envelopes are stored as canonical JSON lines; splice them in instead of re-parsing megabytes.
    let page = match next {
        Some(k) => Value::String(page_to_string(&k)).to_string(),
        None => "null".into(),
    };
    let text = format!(
        "{{\"changes\":[{}],\"page\":{},\"relay_id\":{},\"server_time\":{}}}",
        lines.join(","),
        page,
        Value::String(st.relay_id.clone()),
        Value::String(instant(now_ms()))
    );
    Ok(([(header::CONTENT_TYPE, "application/json")], text).into_response())
}

/// `POST /v1/push`: shape, `v`, `cid` and size checks per change; store what is new; poke the others.
async fn push(State(st): State<Shared>, headers: HeaderMap, body: Body) -> ApiResult {
    let me = device(&st, &headers).await?;
    let l = &st.cfg.limits;
    let v = read_json(&headers, body, l.push_bytes).await?;
    let o = object(&v)?;
    let changes = o.get("changes").and_then(Value::as_array).ok_or_else(|| ApiError::bad("`changes` must be a list."))?;
    if changes.len() > l.push_changes {
        return Err(ApiError::too_large(format!("At most {} changes per push.", l.push_changes)));
    }
    let mut results: Vec<Value> = Vec::with_capacity(changes.len());
    let mut valid: Vec<Envelope> = Vec::new();
    let mut slots: Vec<usize> = Vec::new();
    for raw in changes {
        let cid = raw.get("cid").and_then(Value::as_str).map(str::to_string);
        let checked = Envelope::from_json(raw).and_then(|e| {
            if e.v != ENVELOPE_V {
                Err(stow_engine::change::ChangeError::BadEnvelope(format!("unknown envelope version {}", e.v)))
            } else {
                Ok(e)
            }
        });
        match checked {
            Ok(e) => {
                slots.push(results.len());
                results.push(json!({ "cid": e.cid.to_string(), "status": "stored" }));
                valid.push(e);
            }
            Err(e) => {
                let detail = match &e {
                    stow_engine::change::ChangeError::BadEnvelope(m) | stow_engine::change::ChangeError::BadBody(m) => m.clone(),
                    stow_engine::change::ChangeError::CidMismatch => "cid does not match the envelope".into(),
                    stow_engine::change::ChangeError::TooLarge => "body is larger than 1 MiB decoded".into(),
                };
                results.push(json!({ "cid": cid, "status": "rejected", "error": e.code(), "message": detail }));
            }
        }
    }
    let stored = if valid.is_empty() { vec![] } else { st.with_db(move |db| Ok(db.push(&valid)?)).await? };
    let mut any = false;
    for (slot, s) in slots.into_iter().zip(stored) {
        if s {
            any = true;
        } else {
            results[slot]["status"] = Value::String("duplicate".into());
        }
    }
    if any {
        let _ = st.events.send(Event::Poke { account: me.account_id, origin: me.id });
    }
    Ok(reply(json!({ "results": results }), Some(&st.relay_id)))
}

/// `PUT /v1/snapshots`: `{covers, enc, body, sha256}`; `sha256` is the hex SHA-256 of the `body` string's
/// UTF-8 bytes (the relay never decodes it).
async fn put_snapshot(State(st): State<Shared>, headers: HeaderMap, body: Body) -> ApiResult {
    let me = device(&st, &headers).await?;
    let l = &st.cfg.limits;
    // The body may be up to 64 MiB; allow some room for the JSON wrapper and `covers`.
    let v = read_json(&headers, body, l.snapshot_bytes + (1 << 20)).await?;
    let o = object(&v)?;
    let covers_v = o.get("covers").ok_or_else(|| ApiError::bad("`covers` is required."))?;
    if summary_from_json(covers_v).is_none() {
        return Err(ApiError::bad("`covers` must be a list of [device, dseq, cid]."));
    }
    let enc = o.get("enc").and_then(Value::as_str).filter(|e| enc_ok(e)).ok_or_else(|| ApiError::bad("`enc` must be 1-32 printable ASCII characters."))?;
    let snap = o.get("body").and_then(Value::as_str).ok_or_else(|| ApiError::bad("`body` must be a string."))?;
    if snap.len() > l.snapshot_bytes {
        return Err(ApiError::too_large(format!("A snapshot body is at most {} bytes.", l.snapshot_bytes)));
    }
    let sha = o.get("sha256").and_then(Value::as_str).and_then(parse_hex32).ok_or_else(|| ApiError::bad("`sha256` must be 64 lowercase hex digits."))?;
    if sha256(snap.as_bytes()) != sha {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "SHA256_MISMATCH", "`sha256` does not match `body`."));
    }
    let (covers, enc, snap, by) = (covers_v.to_string(), enc.to_string(), snap.to_string(), me.device_id.clone());
    let (id, stored) = st.with_db(move |db| Ok(db.put_snapshot(&by, &covers, &enc, &snap, &sha)?)).await?;
    if stored {
        let _ = st.events.send(Event::Poke { account: me.account_id, origin: me.id });
    }
    Ok(reply(json!({ "id": id, "status": if stored { "stored" } else { "duplicate" } }), Some(&st.relay_id)))
}

async fn get_snapshot(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>) -> ApiResult {
    device(&st, &headers).await?;
    let s = st.with_db(move |db| Ok(db.get_snapshot(id)?)).await?.ok_or_else(ApiError::not_found)?;
    Ok(reply(
        json!({
            "id": s.id, "covers": serde_json::from_str::<Value>(&s.covers).unwrap_or(Value::Null), "enc": s.enc,
            "body": s.body, "sha256": s.sha256, "size": s.size, "by": s.by, "created_at": s.created_at,
        }),
        Some(&st.relay_id),
    ))
}

/// `POST /v1/compact` (§12.8): `{snapshot: id, upto: [[device, dseq, cid], ...], supersedes?: [id, ...]}`. A device that found the
/// changes under `upto` stable (every member holds them) and uploaded snapshot `id` covering them lets the relay drop
/// their envelopes, and the snapshots that one covers. The relay checks nothing it cannot see: it keeps every header,
/// so summaries and pulls stay exact, and a caller that lacks a dropped change joins the snapshot instead.
async fn compact(State(st): State<Shared>, headers: HeaderMap, body: Body) -> ApiResult {
    device(&st, &headers).await?;
    let v = read_json(&headers, body, 4 << 20).await?;
    let o = object(&v)?;
    let id = o.get("snapshot").and_then(Value::as_i64).ok_or_else(|| ApiError::bad("`snapshot` must be a snapshot id."))?;
    let upto = o.get("upto").and_then(summary_from_json).ok_or_else(|| ApiError::bad("`upto` must be a list of [device, dseq, cid]."))?;
    let supersedes: Vec<i64> = match o.get("supersedes") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => v
            .as_array()
            .and_then(|a| a.iter().map(Value::as_i64).collect::<Option<Vec<_>>>())
            .ok_or_else(|| ApiError::bad("`supersedes` must be a list of snapshot ids."))?,
    };
    let (c, stored, kept) = st
        .with_db(move |db| {
            let c = db.compact(id, &upto, &supersedes)?;
            Ok((c, db.stored_count(), db.change_count()))
        })
        .await?;
    let c = c.ok_or_else(ApiError::not_found)?;
    Ok(reply(
        json!({ "pruned": c.pruned, "pruned_bytes": c.pruned_bytes, "snapshots_dropped": c.snapshots_dropped, "stored": stored, "known": kept }),
        Some(&st.relay_id),
    ))
}

/// `POST /v1/state-hash` (optional divergence check).
async fn state_hash(State(st): State<Shared>, headers: HeaderMap, body: Body) -> ApiResult {
    let me = device(&st, &headers).await?;
    let v = read_json(&headers, body, 4 << 10).await?;
    let o = object(&v)?;
    let h = |k: &str| o.get(k).and_then(Value::as_str).and_then(parse_hex32).ok_or_else(|| ApiError::bad(format!("`{k}` must be 64 lowercase hex digits.")));
    let (covers, state) = (h("covers_sha256")?, h("state_sha256")?);
    let dev = me.device_id.clone();
    let mismatch = st.with_db(move |db| Ok(db.state_hash(&dev, &covers, &state)?)).await?;
    Ok(reply(json!({ "mismatch": mismatch }), Some(&st.relay_id)))
}

/// `GET /v1/ws`: notification only. `{"type":"poke"}` after another device stored something; ping every
/// `ws_ping`; the text `ping` from the client answered with the text `pong` (the heartbeat a Durable Object relay
/// answers too); closed after `ws_idle` without any frame from the client, on revocation, when the same token
/// opens a newer connection, and at shutdown.
async fn ws(State(st): State<Shared>, headers: HeaderMap, upgrade: WebSocketUpgrade) -> ApiResult {
    // Subscribe before authenticating, so a revocation that lands between the token check and the upgrade
    // still closes this connection.
    let events = st.events.subscribe();
    let me = device(&st, &headers).await?;
    let conn = st.conns.fetch_add(1, Ordering::Relaxed);
    // The client only sends pongs, keep-alive frames and the text "ping"; the defaults (64 MiB messages) would let one
    // connection make the relay buffer megabytes it then ignores.
    let upgrade = upgrade.max_message_size(WS_MAX_MESSAGE).max_frame_size(WS_MAX_MESSAGE);
    Ok(upgrade.on_upgrade(move |socket| ws_loop(socket, st, me, conn, events)))
}

/// Largest WebSocket frame or message accepted from a client.
const WS_MAX_MESSAGE: usize = 64 << 10;

async fn ws_loop(mut socket: WebSocket, st: Shared, me: TokenRow, conn: u64, mut events: broadcast::Receiver<Event>) {
    let _ = st.events.send(Event::Opened { token_id: me.id, conn });
    let mut shutdown = st.shutdown.clone();
    if *shutdown.borrow() {
        return;
    }
    let (ping_every, idle) = (st.cfg.limits.ws_ping, st.cfg.limits.ws_idle);
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    let mut last = tokio::time::Instant::now();
    let poke = || Message::Text(r#"{"type":"poke"}"#.into());
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep_until(last + idle) => {
                tracing::debug!(token_id = me.id, "websocket idle, closing");
                break;
            }
            _ = ping.tick() => {
                if socket.send(Message::Ping(Bytes::new())).await.is_err() { break; }
            }
            ev = events.recv() => match ev {
                Ok(Event::Poke { account, origin }) if account == me.account_id && origin != me.id => {
                    if socket.send(poke()).await.is_err() { break; }
                }
                Ok(Event::Revoked { token_id }) if token_id == me.id => break,
                // Connection numbers only grow, so the newest connection of a token wins even when two open at
                // the same time.
                Ok(Event::Opened { token_id, conn: c }) if token_id == me.id && c > conn => break,
                // Missed events: a poke is always safe (the client just exchanges). A missed event may have
                // been this token's revocation, so check the token again.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let id = me.id;
                    if !st.with_db(move |db| Ok(db.token_active(id)?)).await.unwrap_or(false) { break; }
                    if socket.send(poke()).await.is_err() { break; }
                }
                Err(broadcast::error::RecvError::Closed) => break,
                Ok(_) => {}
            },
            msg = socket.recv() => match msg {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => return,
                Some(Ok(Message::Text(t))) if t.as_str() == "ping" => {
                    last = tokio::time::Instant::now();
                    if socket.send(Message::Text("pong".into())).await.is_err() { break; }
                }
                Some(Ok(_)) => last = tokio::time::Instant::now(),
            },
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

// ---------------------------------------------------------------------------------------------- admin

/// `POST /v1/admin/pairing-codes` (admin token): the HTTP form of `stow-relay pair`.
async fn admin_pairing_code(State(st): State<Shared>, headers: HeaderMap) -> ApiResult {
    admin(&st, &headers)?;
    let ttl = st.cfg.limits.pairing_ttl;
    let (code, expires_at) = st.with_db(move |db| Ok(db.create_pairing_code(ttl)?)).await?;
    Ok(reply(json!({ "code": code, "expires_at": expires_at }), Some(&st.relay_id)))
}

async fn admin_devices(State(st): State<Shared>, headers: HeaderMap) -> ApiResult {
    admin(&st, &headers)?;
    let list = st.with_db(|db| Ok(db.list_devices(PERSONAL_ACCOUNT)?)).await?;
    Ok(reply(json!({ "devices": list }), Some(&st.relay_id)))
}

async fn admin_revoke(State(st): State<Shared>, headers: HeaderMap, Path(token_id): Path<i64>) -> ApiResult {
    admin(&st, &headers)?;
    do_revoke(&st, PERSONAL_ACCOUNT, token_id).await
}

/// For logs: a short, non-reversible tag of a token (never log tokens).
pub fn token_tag(token: &str) -> String {
    hex(&sha256(token.as_bytes())[..4])
}
