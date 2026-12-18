//! The HTTP API over a base URL: health and status, auth, push / summary / pull, dedupe, out-of-order chains,
//! forwarding, per-change rejection, the default size limits, devices and revocation, state hashes, the error
//! envelope. Ported from `crates/relay/tests/relay.rs` (its black-box cases) plus the cases that file lacks.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use stow_todo::causal::{Summary, summary_to_json};
use stow_todo::change::{Cid, Dep};
use stow_relay_conformance::*;

fn keys(v: &Value) -> BTreeSet<&str> {
    v.as_object().unwrap_or_else(|| panic!("an object: {v}")).keys().map(String::as_str).collect()
}

#[test]
fn health_and_anonymous_status() {
    let r = Relay::start();
    let anon = r.anon();
    let (s, v) = anon.get("/healthz");
    assert_eq!((s, &v["ok"]), (200, &json!(true)), "{v}");
    assert_instant(&v["server_time"]);
    let (s, v) = anon.get("/v1/status");
    assert_eq!(s, 200);
    assert_eq!(keys(&v), BTreeSet::from(["server_time"]), "only server_time without a token: {v}");
    assert_instant(&v["server_time"]);
    let (s, v) = anon.get("/nope");
    assert_error(s, &v, 404, "NOT_FOUND");
}

#[test]
fn authenticated_status_reports_limits_usage_and_quota() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let v = a.status();
    for k in ["server_time", "relay_id", "min_client", "limits", "usage_bytes", "quota_bytes", "quota_warning"] {
        assert!(v.get(k).is_some(), "status has {k}: {v}");
    }
    assert!(v["relay_id"].as_str().is_some_and(|s| !s.is_empty()), "{v}");
    assert!(v["min_client"].is_string(), "{v}");
    let l = &v["limits"];
    for k in ["body_bytes", "deps", "push_changes", "push_bytes", "pull_changes", "pull_bytes", "snapshot_bytes", "rate_per_sec", "rate_burst"] {
        assert!(l[k].is_number(), "limits.{k}: {v}");
    }
    // The ping timings only where the relay pings (a Durable Object cannot).
    if target().caps().contains(&Cap::WsServerIdle) {
        for k in ["ws_ping_secs", "ws_idle_secs"] {
            assert!(l[k].is_number(), "limits.{k}: {v}");
        }
    }
    assert_eq!((l["body_bytes"].as_u64(), l["deps"].as_u64()), (Some(1 << 20), Some(64)), "envelope limits are the core's");
    // The request limits at their defaults (§14); the shipped client batches up to 200 changes and 3 MiB.
    let req = ["push_changes", "push_bytes", "pull_changes", "pull_bytes"].map(|k| l[k].as_u64());
    assert_eq!(req, [Some(200), Some(4 << 20), Some(1000), Some(8 << 20)], "{v}");
    let before = v["usage_bytes"].as_u64().expect("usage_bytes");
    assert_eq!(v["quota_warning"], false);
    a.push_ok(&chain(dev(0xa1), 3));
    let after = a.status()["usage_bytes"].as_u64().unwrap();
    assert!(after > before, "usage grows with stored changes: {before} -> {after}");
    a.push_ok(&chain(dev(0xa1), 3));
    assert_eq!(a.status()["usage_bytes"].as_u64().unwrap(), after, "duplicates add nothing");
}

#[test]
fn every_authenticated_reply_carries_relay_id_and_server_time() {
    let r = Relay::start();
    let (a, a_id) = r.pair("00000000000000a1", "A");
    let ca = chain(dev(0xa1), 2);
    let id = a.put("/v1/snapshots", &snapshot_json(&json!([]), b"s")).1["id"].as_i64().unwrap();
    let h = sha_hex(b"x");
    let replies = [
        a.get("/v1/status"),
        a.get("/v1/summary"),
        a.get("/v1/devices"),
        a.push(&ca),
        a.post("/v1/pull", &json!({ "have": [] })),
        a.get(&format!("/v1/snapshots/{id}")),
        a.post("/v1/compact", &json!({ "snapshot": id, "upto": [] })),
        a.post("/v1/state-hash", &json!({ "covers_sha256": h, "state_sha256": h })),
        a.delete(&format!("/v1/devices/{a_id}")),
    ];
    let relay_id = replies[0].1["relay_id"].clone();
    for (s, v) in replies {
        assert_eq!(s, 200, "{v}");
        assert_eq!(v["relay_id"], relay_id, "{v}");
        assert_instant(&v["server_time"]);
    }
}

#[test]
fn auth_is_required_everywhere() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let anon = r.anon();
    let bad = r.client("not-a-real-token-not-a-real-token-xx");
    let id = a.put("/v1/snapshots", &snapshot_json(&json!([]), b"s")).1["id"].as_i64().unwrap();
    for c in [&anon, &bad] {
        let h = sha_hex(b"x");
        for (s, v) in [
            c.get("/v1/summary"),
            c.post("/v1/pull", &json!({ "have": [] })),
            c.post("/v1/push", &json!({ "changes": [] })),
            c.get("/v1/devices"),
            c.delete("/v1/devices/1"),
            c.get(&format!("/v1/snapshots/{id}")),
            c.put("/v1/snapshots", &snapshot_json(&json!([]), b"t")),
            c.post("/v1/compact", &json!({ "snapshot": id, "upto": [] })),
            c.post("/v1/state-hash", &json!({ "covers_sha256": h, "state_sha256": h })),
        ] {
            assert_error(s, &v, 401, "AUTH");
        }
        assert_eq!(ws_try(&r.url(), c.token.as_deref()).err(), Some(401), "the WebSocket upgrade needs a token");
    }
    let (s, v) = bad.get("/v1/status");
    assert_error(s, &v, 401, "AUTH");
    assert_eq!(a.get("/v1/status").0, 200);
}

#[test]
fn device_tokens_are_opaque_and_distinct() {
    let r = Relay::start();
    let mut tokens = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for (i, d) in ["00000000000000a1", "00000000000000b2", "00000000000000a1"].iter().enumerate() {
        let (s, v) = r.anon().post("/v1/devices", &json!({ "pairing_code": r.inst.pairing_code(), "device_id": d, "name": format!("D{i}") }));
        assert_eq!(s, 200, "{v}");
        let t = v["device_token"].as_str().expect("device_token");
        assert!((1..=256).contains(&t.len()), "a token is 1-256 characters: {t}");
        assert!(tokens.insert(t.to_string()), "tokens are distinct, even for the same device id");
        assert!(ids.insert(v["token_id"].as_i64().expect("token_id is an integer")));
        assert!(v["relay_id"].as_str().is_some_and(|s| !s.is_empty()), "{v}");
        assert_instant(&v["server_time"]);
        assert_eq!(r.client(t).get("/v1/summary").0, 200);
    }
}

#[test]
fn push_dedupe_out_of_order_and_pull_since_summary() {
    let r = Relay::start();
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
    // The same new cid twice in one request: stored, then duplicate.
    let c6 = chain_from(dev(0xa1), 6, Some(ca[4].cid), 1, "");
    assert_eq!(b.push_ok(&[c6[0].clone(), c6[0].clone()]), ["stored", "duplicate"]);
    let (_, v) = b.push(&c6);
    assert_eq!(v["results"][0]["cid"], json!(c6[0].cid.to_string()), "results carry the cid");

    // Pull since a summary: B has 1-2, so it gets 3-6 in (device, dseq) order.
    let mut have = Summary::new();
    have.entry(dev(0xa1)).or_default().insert((2, ca[1].cid));
    let (got, _) = b.pull_all(&have, 1000);
    assert_eq!(got.iter().map(|e| e.dseq).collect::<Vec<_>>(), [3, 4, 5, 6]);
    assert_eq!(got[..3], ca[2..], "envelopes come back equal");
    // An unknown tip covers nothing (a restored relay, or a fork): everything comes back.
    let mut unknown = Summary::new();
    unknown.entry(dev(0xa1)).or_default().insert((9, Cid([7; 16])));
    assert_eq!(b.pull_all(&unknown, 1000).0.len(), 6);

    // Forwarding: B pushes a third device's chain, with a dep on A.
    let mut cc = chain(dev(0xc3), 2);
    cc[1] = opaque(dev(0xc3), 2, Some(cc[0].cid), vec![Dep { device: dev(0xa1), dseq: 5, cid: ca[4].cid }], b"c3-2");
    assert_eq!(b.push_ok(&cc), ["stored", "stored"]);
    let s = a.summary();
    assert_eq!(s.len(), 2);
    assert_eq!(s[&dev(0xc3)].iter().next().unwrap().1, cc[1].cid);

    // Paging: limit 2 over the 8 changes A lacks from nothing, in (device, dseq, cid) order.
    let (all, pages) = a.pull_all(&Summary::new(), 2);
    assert_eq!(all.len(), 8);
    // The last page is full: its token is null (4 pages) or leads to one empty page (5); `pull_all` checks that page.
    assert!(pages == 4 || pages == 5, "{pages} pages");
    let keys: Vec<_> = all.iter().map(|e| (e.device, e.dseq, e.cid)).collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
}

#[test]
fn a_fork_is_stored_and_advertised_as_two_tips() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let base = chain(dev(0xa1), 2);
    let left = chain_from(dev(0xa1), 3, Some(base[1].cid), 2, "left");
    let right = chain_from(dev(0xa1), 3, Some(base[1].cid), 1, "right");
    a.push_ok(&base);
    a.push_ok(&left);
    a.push_ok(&right);
    let tips: Vec<_> = a.summary()[&dev(0xa1)].iter().copied().collect();
    let mut want = vec![(4, left[1].cid), (3, right[0].cid)];
    want.sort();
    assert_eq!(tips, want);
    // Holding one branch, a caller gets the other.
    let (got, _) = a.pull_all(&tip(&left[1]), 1000);
    assert_eq!(got, right);
}

#[test]
fn malformed_changes_are_rejected_per_change() {
    let r = Relay::start();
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
    let mut no_cid = good.to_json();
    no_cid.as_object_mut().unwrap().remove("cid");
    let body = json!({ "changes": [good.to_json(), wrong_cid, v2.to_json(), extra_key, bad_enc, big.to_json(), too_many_deps.to_json(), 5, no_cid] });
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
            ("rejected", Some("BAD_ENVELOPE")),
        ]
    );
    // A rejection names the cid it was given (null when there was none) and says why.
    assert_eq!(res[1]["cid"], json!("00000000000000000000000000000000"));
    assert_eq!(res[7]["cid"], Value::Null);
    assert_eq!(res[8]["cid"], Value::Null);
    assert!(res[1..].iter().all(|r| r["message"].as_str().is_some_and(|m| !m.is_empty())), "{v}");
    // A body of exactly 1 MiB decoded is accepted.
    assert_eq!(a.push_ok(&[exact]), ["stored"]);
}

#[test]
fn bad_request_bodies_are_400() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    for (s, v) in [
        a.post_raw("/v1/push", "{not json".into()),
        a.post_raw("/v1/push", "[]".into()),
        a.post("/v1/push", &json!({ "changes": "x" })),
        a.post("/v1/push", &json!({})),
        a.post("/v1/pull", &json!({ "have": [["zz", 1, "x"]] })),
        a.post("/v1/pull", &json!({ "have": "x" })),
        a.post("/v1/pull", &json!({ "have": [], "page": "garbage" })),
        a.post("/v1/pull", &json!({ "have": [], "page": 5 })),
        a.post("/v1/pull", &json!({ "have": [], "limit": 0 })),
        a.post("/v1/pull", &json!({ "have": [], "limit": -1 })),
        a.post("/v1/pull", &json!({ "have": [], "limit": "2" })),
        a.post_raw("/v1/pull", "nope".into()),
    ] {
        assert_error(s, &v, 400, "BAD_REQUEST");
    }
    // `have` may be left out (nothing held).
    assert_eq!(a.post("/v1/pull", &json!({})).0, 200);
}

#[test]
fn request_and_page_size_limits_at_their_defaults() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    // More than 200 changes in one push.
    let many = chain(dev(0xa1), 201);
    let (s, v) = a.push(&many);
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");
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
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");
    for part in big.chunks(2) {
        assert!(a.push_ok(part).iter().all(|s| s == "stored"));
    }
    // A pull page holds at most 8 MiB of envelopes: five of the 1.4 MiB envelopes, then the rest.
    let mut have = Summary::new();
    have.entry(dev(0xa1)).or_default().insert((200, many[199].cid));
    let (first, page) = a.pull_page(&have, &Value::Null, None);
    assert_eq!(first.len(), 5, "8 MiB / 1.4 MiB");
    assert!(page.is_string());
    let (got, pages) = a.pull_all(&have, 1000);
    assert_eq!((got.len(), pages), (7, 2));
    // `limit` above 1000 is clamped, not refused.
    let small = chain(dev(0xc3), 1001);
    for part in small.chunks(200) {
        a.push_ok(part);
    }
    have.entry(d).or_default().insert((7, big[6].cid));
    let (s, v) = a.post("/v1/pull", &json!({ "have": summary_to_json(&have), "limit": 5000 }));
    assert_eq!(s, 200);
    assert_eq!(v["changes"].as_array().unwrap().len(), 1000, "clamped to 1000");
    assert!(v["page"].is_string());
}

/// The default push byte limit (4 MiB of request body) exactly, and a client-shaped batch of 3 MiB of envelope text.
#[test]
fn push_bytes_at_the_default_limit() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    // Padded with JSON whitespace, so no relay has to accept an unknown key.
    let at = |n: usize| {
        let head = r#"{"changes":[]}"#;
        format!("{head}{}", " ".repeat(n - head.len()))
    };
    let (s, v) = a.post_raw("/v1/push", at(4 << 20));
    assert_eq!((s, &v["results"]), (200, &json!([])), "exactly 4 MiB is accepted: {v}");
    let (s, v) = a.post_raw("/v1/push", at((4 << 20) + 1));
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");

    // The shipped client's batch: up to 3 MiB of envelope text.
    let d = dev(0xa1);
    let mut envs = vec![opaque(d, 1, None, vec![], &vec![1u8; 1 << 20])];
    envs.push(opaque(d, 2, Some(envs[0].cid), vec![], &vec![2u8; 1 << 20]));
    let used: usize = envs.iter().map(|e| e.to_line().len()).sum();
    let room = (3 << 20) - used;
    let mut n = room * 3 / 4;
    let third = loop {
        let e = opaque(d, 3, Some(envs[1].cid), vec![], &vec![3u8; n]);
        if e.to_line().len() <= room {
            break e;
        }
        n -= 16;
    };
    envs.push(third);
    let text: usize = envs.iter().map(|e| e.to_line().len()).sum();
    assert!(text > (3 << 20) - 64 && text <= 3 << 20, "{text}");
    assert_eq!(a.push_ok(&envs), ["stored", "stored", "stored"]);
}

#[test]
fn devices_are_listed_and_revoked() {
    let r = Relay::start();
    let (a, a_id) = r.pair("00000000000000a1", "A");
    let (b, b_id) = r.pair("00000000000000b2", "B");
    let cb = chain(dev(0xb2), 3);
    assert_eq!(b.push_ok(&cb).len(), 3);
    // A's own request before the listing, so neither row depends on a request seeing its own `last_seen_at`.
    assert_eq!(a.get("/v1/summary").0, 200);

    let (s, v) = a.get("/v1/devices");
    assert_eq!(s, 200);
    let list = v["devices"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    for d in list {
        assert_eq!(
            keys(d),
            BTreeSet::from(["token_id", "device_id", "name", "client_version", "created_at", "last_seen_at", "revoked_at", "current"]),
            "{d}"
        );
        assert_instant(&d["created_at"]);
        assert!(d["revoked_at"].is_null());
        assert_eq!(d["client_version"], "0.1.0");
        // Both tokens have made a request before this one.
        assert_instant(&d["last_seen_at"]);
    }
    let me = list.iter().find(|d| d["token_id"] == a_id).unwrap();
    assert_eq!((&me["device_id"], &me["name"], &me["current"]), (&json!("00000000000000a1"), &json!("A"), &json!(true)));
    assert_eq!(list.iter().find(|d| d["token_id"] == b_id).unwrap()["current"], false);

    // A device token revokes only itself: another id, known or not, is 403 NOT_THIS_DEVICE (never the 401 a client
    // reads as its own revocation), and B keeps working.
    for id in [b_id, 999999] {
        let (s, v) = a.delete(&format!("/v1/devices/{id}"));
        assert_error(s, &v, 403, "NOT_THIS_DEVICE");
    }
    assert_eq!(b.get("/v1/summary").0, 200);
    // B revokes itself (Disconnect).
    let (s, v) = b.delete(&format!("/v1/devices/{b_id}"));
    assert_eq!((s, &v["revoked"]), (200, &json!(true)), "{v}");
    let (s, v) = b.get("/v1/summary");
    assert_error(s, &v, 401, "AUTH");
    assert_eq!(b.push(&chain(dev(0xb2), 1)).0, 401);
    // B's changes are still forwarded.
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, cb);
    let (_, v) = a.get("/v1/devices");
    let row = v["devices"].as_array().unwrap().iter().find(|d| d["token_id"] == b_id).unwrap().clone();
    assert_instant(&row["revoked_at"]);
    // A revoked token cannot revoke again (it is refused before the id is looked at).
    let (s, v) = b.delete(&format!("/v1/devices/{b_id}"));
    assert_error(s, &v, 401, "AUTH");
    // Re-pairing the same device id gets a new token.
    let (b2, b2_id) = r.pair("00000000000000b2", "B again");
    assert_ne!(b2_id, b_id);
    assert_eq!(b2.get("/v1/summary").0, 200);
}

#[test]
fn a_device_can_revoke_its_own_token() {
    let r = Relay::start();
    let (a, a_id) = r.pair("00000000000000a1", "A");
    assert_eq!(a.delete(&format!("/v1/devices/{a_id}")).0, 200);
    assert_eq!(a.get("/v1/summary").0, 401);
}

#[test]
fn operator_api() {
    if !need(Cap::Admin) {
        return;
    }
    let r = Relay::start();
    let (b, b_id) = r.pair("00000000000000b2", "B");
    let admin = r.admin();
    let (s, v) = admin.get("/v1/admin/devices");
    assert_eq!(s, 200, "{v}");
    assert!(v["devices"].as_array().unwrap().iter().any(|d| d["token_id"] == b_id));
    // The operator token is not a device token, and a device token or none is not an operator token.
    assert_eq!(admin.get("/v1/summary").0, 401);
    assert_eq!(b.get("/v1/admin/devices").0, 401);
    let (s, v) = b.post("/v1/admin/pairing-codes", &json!({}));
    assert_error(s, &v, 401, "AUTH");
    let (s, v) = r.anon().post("/v1/admin/pairing-codes", &json!({}));
    assert_error(s, &v, 401, "AUTH");
    // The operator revokes (a lost last device).
    assert_eq!(admin.delete(&format!("/v1/admin/devices/{b_id}")).0, 200);
    assert_eq!(b.get("/v1/summary").0, 401);
    let (s, v) = admin.delete("/v1/admin/devices/999999");
    assert_error(s, &v, 404, "NOT_FOUND");
}

#[test]
fn state_hashes() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let h = |c: &str| sha_hex(c.as_bytes());
    let post = |c: &Client, covers: &str, state: &str| c.post("/v1/state-hash", &json!({ "covers_sha256": h(covers), "state_sha256": h(state) })).1["mismatch"].clone();
    assert_eq!(post(&a, "covers1", "state1"), false);
    assert_eq!(post(&b, "covers1", "state1"), false, "same covers, same state");
    assert_eq!(post(&b, "covers1", "state2"), true, "same covers, different state");
    assert_eq!(post(&b, "covers2", "state9"), false, "nobody else posted these covers");
    for (s, v) in [
        a.post("/v1/state-hash", &json!({ "covers_sha256": "x", "state_sha256": h("s") })),
        a.post("/v1/state-hash", &json!({ "covers_sha256": h("c").to_uppercase(), "state_sha256": h("s") })),
        a.post("/v1/state-hash", &json!({ "covers_sha256": h("c") })),
    ] {
        assert_error(s, &v, 400, "BAD_REQUEST");
    }
}

#[test]
fn summary_lists_chains_and_snapshots() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (s, v) = a.get("/v1/summary");
    assert_eq!(s, 200);
    assert_eq!((&v["chains"], &v["snapshots"]), (&json!([]), &json!([])), "an empty relay");
    let ca = chain(dev(0xa1), 2);
    a.push_ok(&ca);
    let (_, v) = a.get("/v1/summary");
    assert_eq!(v["chains"], summary_to_json(&tip(&ca[1])));
}

// ---------------------------------------------------------------------------------------------- known deviations

/// Every error reply is the JSON envelope (§13.2), including a wrong method and a path id that is not a number.
/// The Rust relay answers these with axum's own rejections (405 with an empty body; 400 `Invalid URL: Cannot parse
/// \`abc\` to a \`i64\`` as text/plain, before the token is checked), so it lacks `Cap::JsonErrorsEverywhere` and
/// this case skips there; a target that declares the capability is held to it. The client never sends either.
#[test]
fn every_error_is_the_json_envelope() {
    if !need(Cap::JsonErrorsEverywhere) {
        return;
    }
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    for (s, v) in [a.get("/v1/push"), a.get("/v1/snapshots/abc"), a.delete("/v1/devices/abc")] {
        assert!((400..500).contains(&s), "{s}");
        let code = v["error"]["code"].as_str().unwrap_or_else(|| panic!("{s}: not the error envelope: {v}")).to_string();
        assert_error(s, &v, s, &code);
    }
}
