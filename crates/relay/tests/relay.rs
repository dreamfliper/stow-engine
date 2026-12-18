//! The relay over real HTTP: pairing, auth refusal,
//! push / summary / pull, dedupe, out-of-order chains, forwarding, paging, size limits, rate limit,
//! revocation, WebSocket pokes and idle close, snapshots, state hashes, restart persistence, the LAN rule
//! and backups. Payloads are opaque (`enc` is not `json-v1`); the relay never decodes them.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use common::*;
use stow_todo::causal::Summary;
use stow_todo::change::{Cid, Dep};
use serde_json::{Value, json};

#[test]
fn health_and_status_without_a_token() {
    let r = Relay::start("health", |_| {});
    let anon = Client::new(&r.url(), None);
    let (s, v) = anon.get("/healthz");
    assert_eq!(s, 200);
    assert_eq!(v["ok"], true);
    let (s, v) = anon.get("/v1/status");
    assert_eq!(s, 200);
    assert!(v["server_time"].is_string());
    assert!(v.get("relay_id").is_none() && v.get("limits").is_none(), "only server_time without a token: {v}");
    let (s, v) = anon.get("/nope");
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("NOT_FOUND")));
}

#[test]
fn pairing_codes_are_one_time_and_expire() {
    let r = Relay::start("pair", |c| c.limits.pairing_ttl = Duration::from_millis(400));
    let admin = r.admin_client();
    let anon = Client::new(&r.url(), None);
    let body = |code: &Value| json!({ "pairing_code": code, "device_id": "00000000000000a1", "name": "Mac" });

    let (_, c1) = admin.post("/v1/admin/pairing-codes", &json!({}));
    let code = c1["code"].clone();
    assert_eq!(code.as_str().unwrap().len(), 8);
    let (s, v) = anon.post("/v1/devices", &body(&code));
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["device_token"].as_str().unwrap().len(), 43);
    assert_eq!(v["account_id"], 1);
    let (s, v) = anon.post("/v1/devices", &body(&code));
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("PAIRING_INVALID")), "a code works once");

    // Lower case with a dash is accepted (typed by hand).
    let (_, c2) = admin.post("/v1/admin/pairing-codes", &json!({}));
    let typed = c2["code"].as_str().unwrap().to_ascii_lowercase();
    let typed = format!("{}-{}", &typed[..4], &typed[4..]);
    let (s, _) = anon.post("/v1/devices", &body(&json!(typed)));
    assert_eq!(s, 200);

    let (_, c3) = admin.post("/v1/admin/pairing-codes", &json!({}));
    std::thread::sleep(Duration::from_millis(600));
    let (s, v) = anon.post("/v1/devices", &body(&c3["code"]));
    assert_eq!((s, v["error"]["code"].as_str()), (403, Some("PAIRING_INVALID")), "expired");

    let (s, v) = anon.post("/v1/devices", &json!({ "pairing_code": "ABCDEFGH", "device_id": "0000000000000000", "name": "x" }));
    assert_eq!(s, 400, "the reserved device id is refused: {v}");
    let (s, _) = anon.post("/v1/devices", &json!({ "pairing_code": "ABCDEFGH", "device_id": "XYZ", "name": "x" }));
    assert_eq!(s, 400);
}

#[test]
fn auth_is_required_everywhere_and_tokens_do_not_cross_roles() {
    let r = Relay::start("auth", |_| {});
    let (dev_c, _) = r.pair("00000000000000a1", "Mac");
    let anon = Client::new(&r.url(), None);
    let bad = Client::new(&r.url(), Some("not-a-real-token-not-a-real-token-xx"));
    let as_admin_on_device_api = Client::new(&r.url(), Some(&r.admin));
    for c in [&anon, &bad, &as_admin_on_device_api] {
        assert_eq!(c.get("/v1/summary").0, 401);
        assert_eq!(c.post("/v1/pull", &json!({ "have": [] })).0, 401);
        assert_eq!(c.post("/v1/push", &json!({ "changes": [] })).0, 401);
        assert_eq!(c.get("/v1/devices").0, 401);
        assert_eq!(c.get("/v1/snapshots/1").0, 401);
        assert_eq!(c.put("/v1/snapshots", &json!({})).0, 401);
        assert_eq!(c.post("/v1/state-hash", &json!({})).0, 401);
    }
    assert_eq!(bad.get("/v1/status").0, 401, "a wrong token is refused, not treated as anonymous");
    let (s, v) = bad.get("/v1/summary");
    assert_eq!(v["error"]["code"], "AUTH", "{s} {v}");
    // A device token is not an admin token.
    assert_eq!(dev_c.post("/v1/admin/pairing-codes", &json!({})).0, 401);
    assert_eq!(dev_c.get("/v1/admin/devices").0, 401);
    assert_eq!(anon.post("/v1/admin/pairing-codes", &json!({})).0, 401);
    // And the device token works.
    let (s, v) = dev_c.get("/v1/status");
    assert_eq!(s, 200);
    assert!(v["relay_id"].as_str().unwrap().len() == 16 && v["limits"]["push_changes"] == 200, "{v}");
}

#[test]
fn push_dedupe_out_of_order_and_pull_since_summary() {
    let r = Relay::start("push", |_| {});
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let ca = chain(dev(0xa1), 5);

    // Out of order: 4 and 5 arrive first. They are stored but not advertised past the gap.
    assert_eq!(a.push_ok(&ca[3..5]), ["stored", "stored"]);
    assert!(a.summary().is_empty(), "a chain with a gap is not advertised: {:?}", a.summary());
    // A pull with an empty summary still returns them (set difference, not a cursor).
    assert_eq!(b.pull_all(&Summary::new(), 1000).0.len(), 2);

    assert_eq!(a.push_ok(&ca[0..3]), ["stored", "stored", "stored"]);
    let s = a.summary();
    assert_eq!(s.get(&dev(0xa1)).unwrap().iter().collect::<Vec<_>>(), [&(5, ca[4].cid)]);

    // Dedupe: the same changes again (also twice inside one request) are duplicates.
    let again = vec![ca[1].clone(), ca[1].clone(), ca[2].clone()];
    assert_eq!(b.push_ok(&again), ["duplicate", "duplicate", "duplicate"]);

    // Pull since a summary: B has 1-2, so it gets 3-5 in (device, dseq) order.
    let mut have = Summary::new();
    have.entry(dev(0xa1)).or_default().insert((2, ca[1].cid));
    let (got, _) = b.pull_all(&have, 1000);
    assert_eq!(got.iter().map(|e| e.dseq).collect::<Vec<_>>(), [3, 4, 5]);
    assert_eq!(got, ca[2..].to_vec(), "envelopes come back byte-for-byte equal");
    // An unknown tip covers nothing (a restored relay, or a fork): everything comes back.
    let mut unknown = Summary::new();
    unknown.entry(dev(0xa1)).or_default().insert((9, Cid([7; 16])));
    assert_eq!(b.pull_all(&unknown, 1000).0.len(), 5);

    // Forwarding: B pushes a third device's chain, with a dep on A.
    let mut cc = chain(dev(0xc3), 2);
    cc[1] = opaque(dev(0xc3), 2, Some(cc[0].cid), vec![Dep { device: dev(0xa1), dseq: 5, cid: ca[4].cid }], b"c3-2");
    assert_eq!(b.push_ok(&cc), ["stored", "stored"]);
    let s = a.summary();
    assert_eq!(s.len(), 2);
    assert_eq!(s[&dev(0xc3)].iter().next().unwrap().1, cc[1].cid);

    // Paging: limit 2 over the 7 changes A lacks from nothing.
    let (all, pages) = a.pull_all(&Summary::new(), 2);
    assert_eq!((all.len(), pages), (7, 4));
    let keys: Vec<_> = all.iter().map(|e| (e.device, e.dseq)).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
}

#[test]
fn malformed_changes_are_rejected_per_change() {
    let r = Relay::start("reject", |_| {});
    let (a, _) = r.pair("00000000000000a1", "A");
    let good = chain(dev(0xa1), 1).remove(0);
    let mut wrong_cid = good.to_json();
    wrong_cid["cid"] = json!("00000000000000000000000000000000");
    let mut v2 = opaque(dev(0xa1), 1, None, vec![], b"x");
    v2.v = 2;
    v2.cid = v2.compute_cid();
    let mut extra_key = good.to_json();
    extra_key["sig"] = json!("x");
    let mut bad_enc = good.to_json();
    bad_enc["enc"] = json!("");
    let big = opaque(dev(0xa1), 2, Some(good.cid), vec![], &vec![7u8; (1 << 20) + 1]);
    let exact = opaque(dev(0xa1), 2, Some(good.cid), vec![], &vec![7u8; 1 << 20]);
    let deps: Vec<Dep> = (1..=65).map(|n| Dep { device: dev(0xb0 + n), dseq: 1, cid: Cid([n as u8; 16]) }).collect();
    let too_many_deps = opaque(dev(0xa1), 2, Some(good.cid), deps, b"d");
    let body = json!({ "changes": [good.to_json(), wrong_cid, v2.to_json(), extra_key, bad_enc, big.to_json(), too_many_deps.to_json(), 5] });
    let (s, v) = a.post("/v1/push", &body);
    assert_eq!(s, 200, "{v}");
    let res = v["results"].as_array().unwrap();
    let codes: Vec<(&str, Option<&str>)> = res.iter().map(|r| (r["status"].as_str().unwrap(), r["error"].as_str())).collect();
    assert_eq!(
        codes,
        [
            ("stored", None),
            ("rejected", Some("CID_MISMATCH")),
            ("rejected", Some("BAD_ENVELOPE")),
            ("rejected", Some("BAD_ENVELOPE")),
            ("rejected", Some("BAD_ENVELOPE")),
            ("rejected", Some("TOO_LARGE")),
            ("rejected", Some("BAD_ENVELOPE")),
            ("rejected", Some("BAD_ENVELOPE")),
        ]
    );
    // A body of exactly 1 MiB decoded is accepted.
    assert_eq!(a.push_ok(&[exact]), ["stored"]);
    // Not JSON / wrong shape.
    assert_eq!(a.post_raw("/v1/push", "{not json".into()).0, 400);
    assert_eq!(a.post("/v1/push", &json!({ "changes": "x" })).0, 400);
    assert_eq!(a.post("/v1/pull", &json!({ "have": [["zz", 1, "x"]] })).0, 400);
    assert_eq!(a.post("/v1/pull", &json!({ "have": [], "page": "garbage" })).0, 400);
}

#[test]
fn request_and_page_size_limits() {
    let r = Relay::start("limits", |_| {});
    let (a, _) = r.pair("00000000000000a1", "A");
    // More than 200 changes in one push.
    let many = chain(dev(0xa1), 201);
    let (s, v) = a.push(&many);
    assert_eq!((s, v["error"]["code"].as_str()), (413, Some("PAYLOAD_TOO_LARGE")));
    assert_eq!(a.push_ok(&many[..200]).len(), 200);

    // A request over 4 MiB: four changes of 1 MiB each (base64 makes each about 1.4 MiB).
    let d = dev(0xb2);
    let mut big = Vec::new();
    let mut prev = None;
    for i in 1..=7u64 {
        let e = opaque(d, i, prev, vec![], &vec![i as u8; 1 << 20]);
        prev = Some(e.cid);
        big.push(e);
    }
    let (s, v) = a.push(&big[..4]);
    assert_eq!((s, v["error"]["code"].as_str()), (413, Some("PAYLOAD_TOO_LARGE")), "{v}");
    for part in big.chunks(2) {
        assert!(a.push_ok(part).iter().all(|s| s == "stored"));
    }
    // A pull page holds at most 8 MiB: five of the 1.4 MiB envelopes, then the rest.
    let mut have = Summary::new();
    have.entry(dev(0xa1)).or_default().insert((200, many[199].cid));
    let (s, v) = a.post("/v1/pull", &json!({ "have": stow_todo::causal::summary_to_json(&have) }));
    assert_eq!(s, 200);
    let first = v["changes"].as_array().unwrap().len();
    assert_eq!(first, 5, "8 MiB / 1.4 MiB");
    assert!(v["page"].is_string());
    let (got, pages) = a.pull_all(&have, 1000);
    assert_eq!((got.len(), pages), (7, 2));
    // `limit` above 1000 is clamped, not refused.
    assert_eq!(a.post("/v1/pull", &json!({ "have": [], "limit": 5000 })).0, 200);
    assert_eq!(a.post("/v1/pull", &json!({ "have": [], "limit": 0 })).0, 400);
}

#[test]
fn rate_limit_per_token() {
    let r = Relay::start("rate", |c| {
        c.limits.rate_per_sec = 1.0;
        c.limits.rate_burst = 5.0;
    });
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let codes: Vec<u16> = (0..8).map(|_| a.get("/v1/summary").0).collect();
    assert_eq!(&codes[..5], [200; 5]);
    assert!(codes[5..].iter().all(|c| *c == 429), "{codes:?}");
    let (_, v) = a.get("/v1/summary");
    assert_eq!(v["error"]["code"], "RATE_LIMITED");
    assert_eq!(b.get("/v1/summary").0, 200, "buckets are per token");
}

#[test]
fn revoked_devices_lose_access_but_their_changes_stay() {
    let r = Relay::start("revoke", |_| {});
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, b_id) = r.pair("00000000000000b2", "B");
    let cb = chain(dev(0xb2), 3);
    assert_eq!(b.push_ok(&cb).len(), 3);

    let (s, v) = a.get("/v1/devices");
    assert_eq!(s, 200);
    let list = v["devices"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list.iter().any(|d| d["device_id"] == "00000000000000a1" && d["current"] == true));

    // A cannot revoke B: a device token revokes only itself (403, never the 401 a client reads as its own revocation),
    // whether the other id exists or not.
    for id in [b_id, 999] {
        let (s, v) = a.delete(&format!("/v1/devices/{id}"));
        assert_eq!((s, v["error"]["code"].as_str()), (403, Some("NOT_THIS_DEVICE")), "{v}");
    }
    assert_eq!(b.get("/v1/summary").0, 200);
    // The operator removes B (the UI's gated remove does this on a relay with sign-in, with `retire {B}`).
    assert_eq!(r.admin_client().delete(&format!("/v1/admin/devices/{b_id}")).0, 200);
    assert_eq!(b.get("/v1/summary").0, 401);
    assert_eq!(b.push(&chain(dev(0xb2), 1)).0, 401);
    // B's changes are still forwarded.
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, cb);
    let (_, v) = a.get("/v1/devices");
    assert!(v["devices"].as_array().unwrap().iter().any(|d| d["token_id"] == b_id && d["revoked_at"].is_string()));
    // Revoking again is fine for the operator; unknown ids are 404 there.
    assert_eq!(r.admin_client().delete(&format!("/v1/admin/devices/{b_id}")).0, 200);
    assert_eq!(r.admin_client().delete("/v1/admin/devices/999").0, 404);
    // A device revokes its own token, after which it is refused.
    let (c, c_id) = r.pair("00000000000000c3", "C");
    assert_eq!(c.delete(&format!("/v1/devices/{c_id}")).0, 200);
    assert_eq!(c.get("/v1/summary").0, 401);
    // The admin can revoke too (a lost last device), and re-pairing the same device id gets a new token.
    let (b2, b2_id) = r.pair("00000000000000b2", "B again");
    assert_eq!(b2.get("/v1/summary").0, 200);
    assert_eq!(r.admin_client().delete(&format!("/v1/admin/devices/{b2_id}")).0, 200);
    assert_eq!(b2.get("/v1/summary").0, 401);
}

fn ws_connect(url: &str, token: &str) -> tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>> {
    use tungstenite::client::IntoClientRequest;
    let mut req = format!("{}/v1/ws", url.replace("http://", "ws://")).into_client_request().unwrap();
    req.headers_mut().insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (ws, _) = tungstenite::connect(req).expect("websocket");
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    }
    ws
}

/// Reads text frames until timeout; true when a poke arrived.
fn got_poke(ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, tries: usize) -> bool {
    for _ in 0..tries {
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => {
                assert_eq!(t.as_str(), r#"{"type":"poke"}"#);
                return true;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => panic!("websocket error {e}"),
        }
    }
    false
}

fn closed(ws: &mut tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>, tries: usize) -> bool {
    for _ in 0..tries {
        match ws.read() {
            Ok(tungstenite::Message::Close(_)) => return true,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => return true,
        }
    }
    false
}

#[test]
fn websocket_pokes_other_devices_and_closes() {
    let r = Relay::start("ws", |c| {
        c.limits.ws_ping = Duration::from_millis(200);
        c.limits.ws_idle = Duration::from_millis(900);
    });
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, b_id) = r.pair("00000000000000b2", "B");
    let a_token = a.token.clone().unwrap();
    let b_token = b.token.clone().unwrap();

    // Without a token the upgrade is refused.
    {
        use tungstenite::client::IntoClientRequest;
        let req = format!("{}/v1/ws", r.url().replace("http://", "ws://")).into_client_request().unwrap();
        assert!(tungstenite::connect(req).is_err());
    }

    let mut wa = ws_connect(&r.url(), &a_token);
    let mut wb = ws_connect(&r.url(), &b_token);
    std::thread::sleep(Duration::from_millis(100));
    a.push_ok(&chain(dev(0xa1), 1));
    assert!(got_poke(&mut wb, 5), "B is poked after A's push");
    assert!(!got_poke(&mut wa, 2), "A is not poked by its own push");
    // A duplicate push stores nothing and pokes nobody.
    a.push_ok(&chain(dev(0xa1), 1));
    assert!(!got_poke(&mut wb, 2));

    // A client that keeps reading answers pings and stays open past the idle limit.
    for _ in 0..5 {
        let _ = got_poke(&mut wb, 1);
    }
    assert!(!closed(&mut wb, 1), "an answering client stays connected");

    // A client that stops reading (no pongs) is closed after the idle limit.
    std::thread::sleep(Duration::from_millis(1300));
    assert!(closed(&mut wa, 5), "idle connection is closed");

    // Revocation (here B's Disconnect, its own token) closes the device's connection.
    assert_eq!(b.delete(&format!("/v1/devices/{b_id}")).0, 200);
    assert!(closed(&mut wb, 5), "revoked token's socket is closed");

    // One connection per device: a second one closes the first.
    let (c, _) = r.pair("00000000000000c3", "C");
    let ct = c.token.clone().unwrap();
    let mut w1 = ws_connect(&r.url(), &ct);
    std::thread::sleep(Duration::from_millis(100));
    let mut w2 = ws_connect(&r.url(), &ct);
    assert!(closed(&mut w1, 5), "the older socket of a token closes");
    assert!(!closed(&mut w2, 1));

    // A message over the 64 KiB client limit closes the connection instead of being buffered.
    let _ = w2.send(tungstenite::Message::Binary(vec![0u8; 100 << 10].into()));
    assert!(closed(&mut w2, 5), "an oversized client message closes the socket");
}

#[test]
fn snapshots_and_state_hashes() {
    let r = Relay::start("snap", |_| {});
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let body = stow_todo::change::base64_encode(b"opaque snapshot bytes");
    let sha = |s: &str| -> String { use sha2::Digest; sha2::Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect() };
    let covers = json!([["00000000000000a1", 3, "5d41402abc4b2a76b9719d911017c592"]]);
    let snap = json!({ "covers": covers, "enc": "json-v1", "body": body, "sha256": sha(&body) });
    let (s, v) = a.put("/v1/snapshots", &snap);
    assert_eq!((s, v["status"].as_str()), (200, Some("stored")), "{v}");
    let id = v["id"].as_i64().unwrap();
    assert_eq!(a.put("/v1/snapshots", &snap).1["status"], "duplicate");
    let mut wrong = snap.clone();
    wrong["sha256"] = json!(sha("other"));
    let (s, v) = a.put("/v1/snapshots", &wrong);
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("SHA256_MISMATCH")));
    let mut bad_covers = snap.clone();
    bad_covers["covers"] = json!("x");
    assert_eq!(a.put("/v1/snapshots", &bad_covers).0, 400);

    let (_, sv) = b.get("/v1/summary");
    let listed = &sv["snapshots"][0];
    assert_eq!((listed["id"].as_i64(), &listed["covers"], listed["by"].as_str()), (Some(id), &covers, Some("00000000000000a1")));
    let (s, got) = b.get(&format!("/v1/snapshots/{id}"));
    assert_eq!(s, 200);
    assert_eq!(got["body"], json!(body));
    assert_eq!(b.get("/v1/snapshots/999").0, 404);

    let h = |c: &str| sha(c);
    let (_, v) = a.post("/v1/state-hash", &json!({ "covers_sha256": h("covers1"), "state_sha256": h("state1") }));
    assert_eq!(v["mismatch"], false);
    let (_, v) = b.post("/v1/state-hash", &json!({ "covers_sha256": h("covers1"), "state_sha256": h("state1") }));
    assert_eq!(v["mismatch"], false, "same covers, same state");
    let (_, v) = b.post("/v1/state-hash", &json!({ "covers_sha256": h("covers1"), "state_sha256": h("state2") }));
    assert_eq!(v["mismatch"], true, "same covers, different state");
    assert_eq!(a.post("/v1/state-hash", &json!({ "covers_sha256": "x", "state_sha256": h("s") })).0, 400);
}

#[test]
fn restart_keeps_changes_tokens_and_relay_id() {
    let mut r = Relay::start("restart", |_| {});
    let (a, _) = r.pair("00000000000000a1", "A");
    let ca = chain(dev(0xa1), 4);
    a.push_ok(&ca);
    let (_, st) = a.get("/v1/status");
    let relay_id = st["relay_id"].clone();
    let summary = a.summary();
    r.restart();
    let a = Client::new(&r.url(), a.token.as_deref());
    let (s, st2) = a.get("/v1/status");
    assert_eq!(s, 200, "the token survives a restart");
    assert_eq!(st2["relay_id"], relay_id);
    assert_eq!(a.summary(), summary);
    assert_eq!(a.push_ok(&ca[..1]), ["duplicate"], "the index is rebuilt from the database");
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, ca);
    // The database is in WAL mode.
    let conn = rusqlite::Connection::open(r.cfg.db_path()).unwrap();
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0)).unwrap();
    assert_eq!(mode, "wal");
}

/// A raw HTTP/1.1 request with a chosen `Host` header.
fn raw_get(addr: std::net::SocketAddr, host: &str, extra: &str) -> u16 {
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "GET /healthz HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n").unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    buf.split(' ').nth(1).unwrap().parse().unwrap()
}

#[test]
fn plain_http_only_for_lan_hosts() {
    let r = Relay::start("lan", |_| {});
    let addr = r.run.as_ref().unwrap().addr;
    assert_eq!(raw_get(addr, "127.0.0.1:1", ""), 200);
    assert_eq!(raw_get(addr, "192.168.1.20:18733", ""), 200);
    assert_eq!(raw_get(addr, "nas.local:18733", ""), 200);
    assert_eq!(raw_get(addr, "[fe80::1]:18733", ""), 200);
    assert_eq!(raw_get(addr, "sync.example.com", ""), 426);
    assert_eq!(raw_get(addr, "203.0.113.7:18733", ""), 426);
    assert_eq!(raw_get(addr, "sync.example.com", "X-Forwarded-Proto: https\r\n"), 200, "behind a TLS proxy");
    drop(r);
    let open = Relay::start("lan-any", |c| c.plain_http = stow_relay::PlainHttp::Any);
    assert_eq!(raw_get(open.run.as_ref().unwrap().addr, "sync.example.com", ""), 200);
}

#[test]
fn backups_are_written_and_pruned() {
    let r = Relay::start("backup", |_| {});
    let (a, _) = r.pair("00000000000000a1", "A");
    a.push_ok(&chain(dev(0xa1), 3));
    let dir = r.cfg.backup_dir();
    let mut made = Vec::new();
    for _ in 0..4 {
        made.push(stow_relay::db::backup(&r.cfg.db_path(), &dir, 2).unwrap());
        std::thread::sleep(Duration::from_millis(5));
    }
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(left.len(), 2, "{left:?}");
    let conn = rusqlite::Connection::open(made.last().unwrap()).unwrap();
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM changes", [], |row| row.get(0)).unwrap();
    assert_eq!(n, 3);
    // Everything the relay writes is private to its user, whatever the umask.
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let wal = r.cfg.db_path().with_extension("sqlite-wal");
    for (p, want) in [
        (r.cfg.data_dir.clone(), 0o700),
        (dir.clone(), 0o700),
        (r.cfg.db_path(), 0o600),
        (wal, 0o600),
        (r.cfg.admin_token_file.clone(), 0o600),
        (made.last().unwrap().clone(), 0o600),
    ] {
        assert_eq!(mode(&p), want, "{}", p.display());
    }
}
