//! Restart survival (`Cap::Restart`, `Cap::KillRestart`; eviction is `Cap::Evict`): everything a relay stores is still
//! there after a clean stop, a kill, or an eviction, on the same URL: changes, the gap rule, tokens and their
//! revocation, unused and used pairing codes, the relay id, snapshots and their anchors, pruned headers, state
//! hashes, the device list.

use serde_json::{Value, json};
use stow_todo::causal::{Summary, summary_to_json};
use stow_todo::change::Envelope;
use stow_relay_conformance::*;

struct Before {
    relay_id: Value,
    summary: Value,
    pulled: Vec<Envelope>,
    devices: Vec<Value>,
    b_last_seen: Value,
    anchor_body: Value,
    unused_code: String,
    used_code: String,
    a: Client,
    b: Client,
    revoked: Client,
    pruned: Envelope,
    gap: Envelope,
}

fn without_last_seen(list: &Value) -> Vec<Value> {
    list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            let mut d = d.clone();
            d.as_object_mut().unwrap().remove("last_seen_at");
            d
        })
        .collect()
}

fn no_time(mut v: Value) -> Value {
    v.as_object_mut().unwrap().remove("server_time");
    v
}

fn fill(r: &Relay) -> Before {
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let (revoked, c_id) = r.pair("00000000000000c3", "C");
    assert_eq!(revoked.delete(&format!("/v1/devices/{c_id}")).0, 200);
    let used_code = r.inst.pairing_code();
    assert_eq!(r.anon().post("/v1/devices", &json!({ "pairing_code": used_code, "device_id": "00000000000000d4", "name": "D" })).0, 200);
    let unused_code = r.inst.pairing_code();

    let ca = chain(dev(0xa1), 4);
    a.push_ok(&ca);
    // B's chain has a gap: 3 is stored but not advertised.
    let cb = chain(dev(0xb2), 3);
    b.push_ok(&cb[..1]);
    b.push_ok(&cb[2..]);
    // An anchor-only snapshot, and a compaction of a1@1-2.
    let hidden = chain(dev(0xd9), 2);
    let (_, v) = a.put("/v1/snapshots", &snapshot_json(&summary_to_json(&tip(&hidden[1])), b"anchor"));
    let anchor_id = v["id"].as_i64().unwrap();
    let (_, v) = a.put("/v1/snapshots", &snapshot_json(&summary_to_json(&tip(&ca[1])), b"a1 at 2"));
    let (s, v) = a.post("/v1/compact", &json!({ "snapshot": v["id"], "upto": summary_to_json(&tip(&ca[1])) }));
    assert_eq!((s, &v["pruned"]), (200, &json!(2)), "{v}");
    // A state hash.
    let h = |s: &str| sha_hex(s.as_bytes());
    assert_eq!(a.post("/v1/state-hash", &json!({ "covers_sha256": h("covers"), "state_sha256": h("state-a") })).1["mismatch"], false);

    let (_, summary) = a.get("/v1/summary");
    let (_, devices) = a.get("/v1/devices");
    Before {
        relay_id: a.status()["relay_id"].clone(),
        summary: json!({ "chains": summary["chains"], "snapshots": summary["snapshots"] }),
        pulled: a.pull_all(&Summary::new(), 1000).0,
        devices: without_last_seen(&devices),
        b_last_seen: devices["devices"].as_array().unwrap().iter().find(|d| d["device_id"] == "00000000000000b2").unwrap()["last_seen_at"].clone(),
        anchor_body: no_time(a.get(&format!("/v1/snapshots/{anchor_id}")).1),
        unused_code,
        used_code,
        pruned: ca[0].clone(),
        gap: cb[2].clone(),
        a,
        b,
        revoked,
    }
}

fn check(r: &Relay, x: &Before) {
    let a = &x.a;
    // The device list first, before B makes a request after the restart (which would write its last_seen_at).
    let (s, devices) = a.get("/v1/devices");
    assert_eq!(s, 200, "the token survives");
    assert_eq!(without_last_seen(&devices), x.devices, "the device list survives");
    let b_row = devices["devices"].as_array().unwrap().iter().find(|d| d["device_id"] == "00000000000000b2").unwrap();
    assert_instant(&x.b_last_seen);
    assert_eq!(b_row["last_seen_at"], x.b_last_seen, "last_seen_at survives");
    assert_eq!(a.status()["relay_id"], x.relay_id, "the relay id survives");
    let (_, summary) = a.get("/v1/summary");
    assert_eq!(json!({ "chains": summary["chains"], "snapshots": summary["snapshots"] }), x.summary, "chains, anchors, pruned headers and the snapshot list survive");
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, x.pulled, "the stored envelopes survive (the pruned ones stay out)");
    assert!(x.pulled.contains(&x.gap), "a change behind a gap is still stored");
    assert_eq!(a.push_ok(&[x.pruned.clone()]), ["duplicate"], "a pruned change is still known");
    assert_eq!(x.b.push_ok(&[x.gap.clone()]), ["duplicate"], "the index is rebuilt");
    let id = x.anchor_body["id"].as_i64().unwrap();
    assert_eq!(no_time(a.get(&format!("/v1/snapshots/{id}")).1), x.anchor_body, "snapshot bodies survive");
    assert_eq!(x.revoked.get("/v1/summary").0, 401, "a revocation survives");
    let h = |s: &str| sha_hex(s.as_bytes());
    assert_eq!(x.b.post("/v1/state-hash", &json!({ "covers_sha256": h("covers"), "state_sha256": h("state-b") })).1["mismatch"], true, "state hashes survive");
    let pair = |code: &str| r.anon().post("/v1/devices", &json!({ "pairing_code": code, "device_id": "00000000000000e5", "name": "E" }));
    assert_eq!(pair(&x.used_code).0, 403, "a used code stays used");
    assert_eq!(pair(&x.unused_code).0, 200, "an unused code survives");
}

#[test]
fn a_clean_restart_keeps_everything() {
    if !need(Cap::Restart) {
        return;
    }
    let mut r = Relay::start();
    let x = fill(&r);
    let url = r.url();
    r.restart(false);
    assert_eq!(r.url(), url, "the same URL");
    check(&r, &x);
}

#[test]
fn a_killed_relay_keeps_everything() {
    if !need(Cap::KillRestart) {
        return;
    }
    let mut r = Relay::start();
    let x = fill(&r);
    r.restart(true);
    check(&r, &x);
}

#[test]
fn an_evicted_relay_keeps_everything() {
    if !need(Cap::Evict) {
        return;
    }
    let mut r = Relay::start();
    let x = fill(&r);
    r.inst.evict();
    check(&r, &x);
}
