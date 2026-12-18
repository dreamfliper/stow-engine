//! Sign-in (only a relay on Cloudflare Durable Objects, not in this repository, has it): a browser sign-in yields a
//! one-time login code, `POST /v1/login` turns it into an ordinary device token of the account's space, and the routes
//! that act on other devices or on the account need a fresh sign-in of a member of the bearer's space. The launcher
//! runs the browser part against a fake Google ([`Cap::Login`]); its allowlist admits alice, bob, carol, dave, erin
//! and unverified (`<name>@example.com`), and nobody else. A relay without the capability answers 404 to every route.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use stow_relay_conformance::*;

const A: &str = "00000000000000a1";
const B: &str = "00000000000000b2";
const C: &str = "00000000000000c3";

/// `POST` with a sign-in's code and verifier plus `extra`.
fn with_code(flow: &Value, extra: Value) -> Value {
    let mut b = json!({ "login_code": flow["code"], "verifier": flow["verifier"] });
    for (k, v) in extra.as_object().unwrap() {
        b[k] = v.clone();
    }
    b
}

/// One character of a login code changed (the alphabet has no 0, 1, I, L, O).
fn flip(code: &str, at: usize) -> String {
    let mut c: Vec<char> = code.chars().collect();
    c[at] = if c[at] == 'A' { 'B' } else { 'A' };
    c.into_iter().collect()
}

#[test]
fn sign_in_routes_are_not_found_on_a_relay_without_sign_in() {
    if target().caps().contains(&Cap::Login) {
        loud("CONFORMANCE NOTE sign_in_routes_are_not_found_on_a_relay_without_sign_in: the target has `login`; tests/login.rs covers the routes");
        return;
    }
    let r = Relay::start();
    let anon = r.anon();
    let (a, _) = r.pair(A, "A");
    for path in ["/v1/auth/google/start?c=x&a=y", "/v1/auth/google/callback?state=x&code=y", "/v1/account/deletions/ABCDEFGHJKMNPQRSTUVWXYZ234567892ABCD"] {
        assert_eq!(anon.get(path).0, 404, "{path}");
    }
    for path in ["/v1/login", "/v1/account/remove-device", "/v1/account/delete"] {
        assert_eq!(anon.post(path, &json!({})).0, 404, "{path}");
        assert_eq!(a.post(path, &json!({})).0, 404, "{path} with a token");
    }
}

#[test]
fn a_login_yields_a_device_token_of_a_new_space() {
    if !need(Cap::Login) {
        return;
    }
    let r = Relay::start();
    let flow = r.sign_in("alice", "login");
    assert_eq!(flow["email"], "alice@example.com", "{flow}");
    let (s, v) = r.login_with(&flow, A, "Mac");
    assert_eq!(s, 200, "{v}");
    for k in ["device_token", "space", "relay_id"] {
        assert!(v[k].as_str().is_some_and(|t| !t.is_empty()), "{k}: {v}");
    }
    assert!(v["token_id"].is_i64(), "{v}");
    assert_eq!((&v["new_account"], &v["received_data"]), (&json!(true), &json!(false)), "{v}");
    assert_instant(&v["server_time"]);
    // An ordinary device token: the device list, a push, the status.
    let a = r.client(v["device_token"].as_str().unwrap());
    let (s, list) = a.get("/v1/devices");
    assert_eq!(s, 200, "{list}");
    let list = list["devices"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!((&list[0]["device_id"], &list[0]["name"], &list[0]["current"], &list[0]["token_id"]), (&json!(A), &json!("Mac"), &json!(true), &v["token_id"]));
    a.push_ok(&chain(dev(0xa1), 2));
    assert_eq!(a.status()["relay_id"], v["relay_id"]);
    // Its space is not the launcher's: a device paired there sees nothing of it.
    let (p, _) = r.pair(B, "Paired");
    assert!(p.summary().is_empty());
}

#[test]
fn a_second_device_of_the_account_gets_the_same_space_and_another_person_another() {
    if !need(Cap::Login) {
        return;
    }
    let r = Relay::start();
    let (a, va) = r.login("alice", A, "Mac");
    let envs = chain(dev(0xa1), 3);
    a.push_ok(&envs);
    let (b, vb) = r.login("alice", B, "Phone");
    assert_eq!(vb["space"], va["space"]);
    assert_ne!(vb["token_id"], va["token_id"]);
    assert_eq!((&vb["new_account"], &vb["received_data"]), (&json!(false), &json!(true)), "{vb}");
    let (got, _) = b.pull_all(&stow_todo::causal::Summary::new(), 1000);
    assert_eq!(got.iter().map(|e| e.cid).collect::<Vec<_>>(), envs.iter().map(|e| e.cid).collect::<Vec<_>>());
    assert_eq!(a.get("/v1/devices").1["devices"].as_array().unwrap().len(), 2);
    // Another allowlisted person: an account and a space of their own.
    let (c, vc) = r.login("bob", C, "Bob's");
    assert_ne!(vc["space"], va["space"]);
    assert_eq!((&vc["new_account"], &vc["received_data"]), (&json!(true), &json!(false)), "{vc}");
    assert!(c.summary().is_empty());
}

#[test]
fn forged_replayed_and_mismatched_codes_are_refused() {
    if !need(Cap::Login) {
        return;
    }
    let r = Relay::start();
    let anon = r.anon();
    let dev_body = json!({ "device_id": A, "name": "Mac" });
    let flow = r.sign_in("alice", "login");
    let code = flow["code"].as_str().unwrap().to_string();
    // Forged: one symbol changed, a well-formed code never issued, the code with another verifier.
    for bad in [flip(&code, 3), flip(&code, code.len() - 1), "A".repeat(code.len())] {
        let (s, v) = anon.post("/v1/login", &with_code(&json!({ "code": bad, "verifier": flow["verifier"] }), dev_body.clone()));
        assert_error(s, &v, 403, "LOGIN_INVALID");
    }
    let other = r.sign_in("alice", "login");
    let (s, v) = anon.post("/v1/login", &with_code(&json!({ "code": code, "verifier": other["verifier"] }), dev_body.clone()));
    assert_error(s, &v, 403, "LOGIN_INVALID");
    // Malformed requests are 400 and spend nothing.
    for b in [json!({ "login_code": code, "device_id": A, "name": "Mac" }), json!({ "login_code": code, "verifier": flow["verifier"], "device_id": "XYZ", "name": "Mac" }), json!([])] {
        let (s, v) = anon.post("/v1/login", &b);
        assert_error(s, &v, 400, "BAD_REQUEST");
    }
    // The code still works once (typed loosely, as a pairing code), then never again.
    let (s, v) = anon.post("/v1/login", &with_code(&json!({ "code": code.to_ascii_lowercase(), "verifier": flow["verifier"] }), dev_body.clone()));
    assert_eq!(s, 200, "{v}");
    let (s, v) = anon.post("/v1/login", &with_code(&flow, dev_body.clone()));
    assert_error(s, &v, 403, "LOGIN_INVALID");
    // A `manage` code is not a login code.
    let manage = r.sign_in("alice", "manage");
    let (s, v) = anon.post("/v1/login", &with_code(&manage, json!({ "device_id": B, "name": "Phone" })));
    assert_error(s, &v, 403, "LOGIN_INVALID");
}

#[test]
fn sign_up_is_closed_to_identities_not_on_the_allowlist() {
    if !need(Cap::Login) {
        return;
    }
    let r = Relay::start();
    let refused = r.sign_in("mallory", "login");
    assert_eq!((&refused["error"], refused.get("code")), (&json!("SIGNUP_CLOSED"), None), "{refused}");
    // An address Google has not verified is refused too (the allowlist is keyed on the address).
    let unverified = r.sign_in("unverified", "login");
    assert_eq!(unverified["error"], "LOGIN_FAILED", "{unverified}");
    // An allowlisted identity with no account cannot manage anything.
    assert_eq!(r.sign_in("carol", "manage")["error"], "NO_ACCOUNT");
    // The refusals created nothing: the first login of an allowlisted identity is still a new account.
    let (_, v) = r.login("carol", A, "Mac");
    assert_eq!(v["new_account"], true);
}

#[test]
fn plain_revoke_is_self_only_and_removing_another_device_needs_a_fresh_sign_in_of_a_member() {
    if !need(Cap::Login) {
        return;
    }
    let r = Relay::start();
    let (a, _) = r.login("alice", A, "Mac");
    let (b, vb) = r.login("alice", B, "Phone");
    let b_id = vb["token_id"].as_i64().unwrap();
    // The plain route: another device's id is 403 NOT_THIS_DEVICE (never a 401), and B keeps working.
    let (s, v) = a.delete(&format!("/v1/devices/{b_id}"));
    assert_error(s, &v, 403, "NOT_THIS_DEVICE");
    assert_eq!(b.get("/v1/summary").0, 200);
    let remove = |c: &Client, flow: &Value| c.post("/v1/account/remove-device", &with_code(flow, json!({ "token_id": b_id })));
    // A fresh sign-in of someone who is not a member of A's space: refused, whoever's account it is.
    r.login("bob", C, "Bob's");
    let (s, v) = remove(&a, &r.sign_in("bob", "manage"));
    assert_error(s, &v, 403, "NOT_A_MEMBER");
    // A login code is not a manage code; no bearer is 401.
    let (s, v) = remove(&a, &r.sign_in("alice", "login"));
    assert_error(s, &v, 403, "LOGIN_INVALID");
    let fresh = r.sign_in("alice", "manage");
    let (s, v) = remove(&r.anon(), &fresh);
    assert_error(s, &v, 401, "AUTH");
    assert_eq!(b.get("/v1/summary").0, 200);
    // A member's fresh sign-in removes B.
    let (s, v) = remove(&a, &fresh);
    assert_eq!((s, &v["revoked"]), (200, &json!(true)), "{v}");
    let (s, v) = b.get("/v1/summary");
    assert_error(s, &v, 401, "AUTH");
    assert_eq!(a.get("/v1/summary").0, 200);
    // The code was spent.
    let (s, v) = remove(&a, &fresh);
    assert_error(s, &v, 403, "LOGIN_INVALID");
    // A still revokes itself on the plain route (Disconnect).
    let a_id = a.get("/v1/devices").1["devices"].as_array().unwrap().iter().find(|d| d["current"] == true).unwrap()["token_id"].as_i64().unwrap();
    assert_eq!(a.delete(&format!("/v1/devices/{a_id}")).0, 200);
    assert_eq!(a.get("/v1/summary").0, 401);
}

#[test]
fn deleting_the_account_wipes_its_space_and_every_device_gets_401() {
    if !need(Cap::Login) {
        return;
    }
    let r = Relay::start();
    let (a, va) = r.login("alice", A, "Mac");
    a.push_ok(&chain(dev(0xa1), 2));
    let (b, _) = r.login("alice", B, "Phone");
    let mut ws = ws_connect(&r.url(), b.token.as_deref().unwrap());
    let (s, v) = a.post("/v1/account/delete", &with_code(&r.sign_in("alice", "manage"), json!({})));
    assert_eq!(s, 200, "{v}");
    let id = v["deletion"]["id"].as_str().expect("deletion id").to_string();
    assert!(["pending", "done"].contains(&v["deletion"]["state"].as_str().unwrap()), "{v}");
    assert_instant(&v["deletion"]["started_at"]);
    // The status needs no token (the device's is gone by then); it reaches done.
    let t0 = Instant::now();
    loop {
        let (s, st) = r.anon().get(&format!("/v1/account/deletions/{id}"));
        assert_eq!(s, 200, "{st}");
        if st["deletion"]["state"] == "done" {
            assert_instant(&st["deletion"]["done_at"]);
            break;
        }
        assert!(t0.elapsed() < Duration::from_secs(60), "the deletion never finished: {st}");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(ws_closes(&mut ws, Duration::from_secs(5)), "B's socket stays open");
    for c in [&a, &b] {
        let (s, v) = c.get("/v1/summary");
        assert_error(s, &v, 401, "AUTH");
    }
    // A forged receipt is not found.
    assert_eq!(r.anon().get(&format!("/v1/account/deletions/{}", flip(&id, 30))).0, 404);
    // Signing in again is a new account with a new, empty space.
    let (c, vc) = r.login("alice", C, "Mac again");
    assert_eq!(vc["new_account"], true);
    assert_ne!(vc["space"], va["space"]);
    assert!(c.summary().is_empty());
}
