//! Limits and quotas, with the test-only overrides (`Cap::Limits`): push count and bytes, the 413 drain, snapshot
//! size, the per-token rate limit, the soft quota. The defaults are in `http.rs`.

use serde_json::json;
use stow_relay_conformance::*;

#[test]
fn push_count_cap() {
    let Some(r) = Relay::start_with(&[("PUSH_CHANGES", "5")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    assert_eq!(a.status()["limits"]["push_changes"], 5);
    let ca = chain(dev(0xa1), 6);
    let (s, v) = a.push(&ca);
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");
    assert!(a.summary().is_empty(), "a refused push stores nothing");
    assert_eq!(a.push_ok(&ca[..5]).len(), 5);
}

#[test]
fn push_bytes_cap_answers_413_after_reading_the_body() {
    let Some(r) = Relay::start_with(&[("PUSH_BYTES", "65536")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    assert_eq!(a.status()["limits"]["push_bytes"], 65536);
    let d = dev(0xa1);
    let e1 = opaque(d, 1, None, vec![], &[1u8; 40_000]);
    let e2 = opaque(d, 2, Some(e1.cid), vec![], &[2u8; 40_000]);
    let (s, v) = a.push(&[e1.clone(), e2.clone()]);
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");
    // Megabytes over the limit: the client still gets the 413 reply, not a broken pipe.
    let filler = "x".repeat(3 << 20);
    let (s, v) = a.post_raw("/v1/push", format!("{{\"changes\":[],\"pad\":\"{filler}\"}}"));
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");
    // One at a time fits.
    assert_eq!(a.push_ok(&[e1]), ["stored"]);
    assert_eq!(a.push_ok(&[e2]), ["stored"]);
}

#[test]
fn a_declared_body_far_over_the_limit_is_refused_at_once() {
    let Some(r) = Relay::start_with(&[("PUSH_BYTES", "65536")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    let token = a.token.clone().unwrap();
    // A Content-Length of 64 MiB, and no body sent: the reply must come without the body.
    let head = format!("POST /v1/push HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n", 64 << 20);
    let (s, body) = raw_http(&r.url(), &head, b"");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|_| json!(body));
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");
}

#[test]
fn snapshot_size_cap() {
    let Some(r) = Relay::start_with(&[("SNAPSHOT_BYTES", "1000")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    assert_eq!(a.status()["limits"]["snapshot_bytes"], 1000);
    let at = |n: usize| {
        let body = "A".repeat(n);
        json!({ "covers": [], "enc": "json-v1", "sha256": sha_hex(body.as_bytes()), "body": body })
    };
    let (s, v) = a.put("/v1/snapshots", &at(1001));
    assert_error(s, &v, 413, "PAYLOAD_TOO_LARGE");
    let (s, v) = a.put("/v1/snapshots", &at(1000));
    assert_eq!((s, &v["status"]), (200, &json!("stored")), "{v}");
}

#[test]
fn rate_limit_per_token() {
    let Some(r) = Relay::start_with(&[("RATE_PER_SEC", "0.001"), ("RATE_BURST", "5")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let codes: Vec<u16> = (0..8).map(|_| a.get("/v1/summary").0).collect();
    assert_eq!(&codes[..5], [200; 5]);
    assert!(codes[5..].iter().all(|c| *c == 429), "{codes:?}");
    let (s, v) = a.get("/v1/summary");
    assert_error(s, &v, 429, "RATE_LIMITED");
    assert_eq!(b.get("/v1/summary").0, 200, "buckets are per token");
}

#[test]
fn quota_is_a_soft_warning() {
    let Some(r) = Relay::start_with(&[("QUOTA_BYTES", "2000")]) else { return };
    let (a, _) = r.pair("00000000000000a1", "A");
    let st = a.status();
    assert_eq!((&st["quota_bytes"], &st["quota_warning"]), (&json!(2000), &json!(false)), "{st}");
    let big = opaque(dev(0xa1), 1, None, vec![], &[9u8; 3000]);
    assert_eq!(a.push_ok(&[big.clone()]), ["stored"], "over the quota is still stored");
    let st = a.status();
    assert!(st["usage_bytes"].as_u64().unwrap() > 2000, "{st}");
    assert_eq!(st["quota_warning"], true, "{st}");
    assert_eq!(a.push_ok(&chain_from(dev(0xa1), 2, Some(big.cid), 1, "")), ["stored"], "a warning, not a refusal");
}
