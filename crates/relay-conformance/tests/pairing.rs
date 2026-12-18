//! Pairing: `POST /v1/devices` with a one-time code. Codes come from the launcher (the Rust relay's operator API);
//! their format is the relay's business, but a code works once, expires, and is compared ignoring case, spaces and
//! dashes (§13.3: codes are typed by hand).

use std::time::Duration;

use serde_json::{Value, json};
use stow_relay_conformance::*;

fn body(code: &str, device: &str, name: &str) -> Value {
    json!({ "pairing_code": code, "device_id": device, "name": name })
}

#[test]
fn pairing_codes_work_once_and_are_typed_loosely() {
    let r = Relay::start();
    let anon = r.anon();
    let code = r.inst.pairing_code();
    let (s, v) = anon.post("/v1/devices", &body(&code, "00000000000000a1", "Mac"));
    assert_eq!(s, 200, "{v}");
    let (s, v) = anon.post("/v1/devices", &body(&code, "00000000000000a1", "Mac"));
    assert_error(s, &v, 403, "PAIRING_INVALID");

    // Lower case with a dash in the middle, and spaces around, is the same code.
    let code = r.inst.pairing_code();
    let lower = code.to_ascii_lowercase();
    let mid = lower.len() / 2;
    let typed = format!(" {}-{} ", &lower[..mid], &lower[mid..]);
    let (s, v) = anon.post("/v1/devices", &body(&typed, "00000000000000b2", "Phone"));
    assert_eq!(s, 200, "{typed}: {v}");

    let (s, v) = anon.post("/v1/devices", &body("ABCDEFGH", "00000000000000c3", "x"));
    assert_error(s, &v, 403, "PAIRING_INVALID");
}

#[test]
fn pairing_requests_are_validated() {
    let r = Relay::start();
    let anon = r.anon();
    let code = r.inst.pairing_code();
    for b in [
        body(&code, "0000000000000000", "reserved id"),
        body(&code, "XYZ", "x"),
        body(&code, "00000000000000A1", "upper-case hex"),
        body(&code, "00000000000000a1", ""),
        body(&code, "00000000000000a1", &"n".repeat(201)),
        json!({ "pairing_code": code, "device_id": "00000000000000a1" }),
        json!({ "device_id": "00000000000000a1", "name": "x" }),
        json!({ "pairing_code": code, "device_id": "00000000000000a1", "name": "x", "client_version": 5 }),
        json!([]),
    ] {
        let (s, v) = anon.post("/v1/devices", &b);
        assert_error(s, &v, 400, "BAD_REQUEST");
    }
    let (s, v) = anon.post_raw("/v1/devices", "{".into());
    assert_error(s, &v, 400, "BAD_REQUEST");
    // The code was not spent by the refused requests; `client_version` is optional; a 200-byte name is fine.
    let (s, v) = anon.post("/v1/devices", &body(&code, "00000000000000a1", &"n".repeat(200)));
    assert_eq!(s, 200, "{v}");
    let t = v["device_token"].as_str().unwrap();
    let (_, v) = r.client(t).get("/v1/devices");
    assert_eq!(v["devices"][0]["client_version"], Value::Null);
}

#[test]
fn pairing_codes_expire() {
    let Some(r) = Relay::start_with(&[("PAIRING_TTL_MS", "400")]) else { return };
    let code = r.inst.pairing_code();
    std::thread::sleep(Duration::from_millis(700));
    let (s, v) = r.anon().post("/v1/devices", &body(&code, "00000000000000a1", "Mac"));
    assert_error(s, &v, 403, "PAIRING_INVALID");
    let code = r.inst.pairing_code();
    assert_eq!(r.anon().post("/v1/devices", &body(&code, "00000000000000a1", "Mac")).0, 200, "a fresh code works");
}

/// The attempts use a code the relay can route (a spent one of its own), so a relay with one bucket per space
/// passes as well as one with a single relay-wide bucket; a bare made-up code could reach no space's bucket.
#[test]
fn pairing_attempts_are_rate_limited_for_every_caller_of_the_space() {
    let Some(r) = Relay::start_with(&[("PAIRING_PER_SEC", "0.001"), ("PAIRING_BURST", "3")]) else { return };
    let anon = r.anon();
    let spent = r.inst.pairing_code();
    assert_eq!(anon.post("/v1/devices", &body(&spent, "00000000000000a1", "x")).0, 200);
    // Retry the spent code until the bucket is empty: 403 while it lasts, then 429. Whether the successful redeem
    // drew from the bucket or not, at most 4 more attempts empty a burst of 3.
    let mut tries = Vec::new();
    for _ in 0..4 {
        let (s, v) = anon.post("/v1/devices", &body(&spent, "00000000000000a1", "x"));
        tries.push(s);
        if s == 429 {
            assert_error(s, &v, 429, "RATE_LIMITED");
            break;
        }
        assert_error(s, &v, 403, "PAIRING_INVALID");
    }
    assert_eq!(tries.last(), Some(&429), "a burst of 3 runs out: {tries:?}");
    // A valid code from another caller is refused too: the bucket is shared, the caller has no token yet.
    let code = r.inst.pairing_code();
    let (s, v) = r.anon().post("/v1/devices", &body(&code, "00000000000000b2", "y"));
    assert_error(s, &v, 429, "RATE_LIMITED");
}
