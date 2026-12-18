//! The differential test: one scripted sequence of requests, recorded as normalised JSON and compared with the
//! transcript the Rust relay produced (`tests/golden/differential.json`). Normalisation masks what the contract
//! leaves to each relay (times, tokens, the relay id, byte counts of its own storage and its soft quota, error
//! message wording), drops what a relay may leave out (`account_id`; the ping timings of `limits`, which only a
//! `ws_server_idle` relay reports) and maps ids and page tokens to the order they first appear, so references
//! between steps still count.
//! `STOW_CONFORMANCE_BLESS=1` rewrites the golden file (do that only from the Rust relay).

use std::collections::BTreeMap;

use serde_json::{Value, json};
use stow_todo::causal::{Summary, summary_to_json};
use stow_relay_conformance::*;

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/differential.json");

/// Keys a relay may leave out of any reply: dropped before comparing.
const OPTIONAL_KEYS: [&str; 1] = ["account_id"];
/// `limits` entries only a relay with `ws_server_idle` reports.
const OPTIONAL_LIMITS: [&str; 2] = ["ws_ping_secs", "ws_idle_secs"];

#[derive(Default)]
struct Norm {
    ids: BTreeMap<(String, String), usize>,
}

impl Norm {
    fn ordinal(&mut self, kind: &str, v: &Value) -> Value {
        if v.is_null() {
            return Value::Null;
        }
        let n = self.ids.len();
        let k = (kind.to_string(), v.to_string());
        let i = *self.ids.entry(k).or_insert(n);
        let same_kind = self.ids.iter().filter(|((kd, _), j)| kd == kind && **j <= i).count();
        json!(format!("<{kind}#{same_kind}>"))
    }

    fn value(&mut self, key: Option<&str>, v: &Value) -> Value {
        match (key, v) {
            (Some("server_time" | "created_at" | "expires_at" | "last_seen_at" | "revoked_at"), Value::String(_)) => json!("<time>"),
            (Some("relay_id"), Value::String(_)) => json!("<relay_id>"),
            (Some("device_token"), Value::String(_)) => json!("<token>"),
            (Some("message"), Value::String(_)) => json!("<message>"),
            (Some("usage_bytes" | "pruned_bytes" | "quota_bytes"), Value::Number(_)) => json!("<bytes>"),
            (Some("limits"), Value::Object(m)) => {
                let mut k: Vec<&String> = m.keys().filter(|k| !OPTIONAL_LIMITS.contains(&k.as_str())).collect();
                k.sort();
                json!(k)
            }
            // Lists whose order the contract leaves open: sorted after masking.
            (Some("chains" | "devices" | "snapshots"), Value::Array(a)) => {
                let mut items: Vec<Value> = a.iter().map(|x| self.value(None, x)).collect();
                items.sort_by_key(|x| x.to_string());
                Value::Array(items)
            }
            (Some("token_id"), _) => self.ordinal("token", v),
            (Some("id"), _) => self.ordinal("snapshot", v),
            (Some("page"), Value::String(_)) => self.ordinal("page", v),
            (_, Value::Object(m)) => Value::Object(m.iter().filter(|(k, _)| !OPTIONAL_KEYS.contains(&k.as_str())).map(|(k, x)| (k.clone(), self.value(Some(k), x))).collect()),
            (_, Value::Array(a)) => Value::Array(a.iter().map(|x| self.value(None, x)).collect()),
            _ => v.clone(),
        }
    }
}

struct Transcript {
    norm: Norm,
    steps: Vec<Value>,
}

impl Transcript {
    fn rec(&mut self, step: &str, (status, body): (u16, Value)) -> Value {
        let n = self.norm.value(None, &body);
        self.steps.push(json!({ "step": step, "status": status, "body": n }));
        body
    }
}

fn script() -> Vec<Value> {
    let r = Relay::start();
    let mut t = Transcript { norm: Norm::default(), steps: Vec::new() };
    let anon = r.anon();
    t.rec("anonymous status", anon.get("/v1/status"));
    t.rec("unknown path", anon.get("/nope"));
    let pair = |t: &mut Transcript, device: &str, name: &str| {
        let code = r.inst.pairing_code();
        let v = t.rec(&format!("pair {name}"), anon.post("/v1/devices", &json!({ "pairing_code": code, "device_id": device, "name": name, "client_version": "0.1.0" })));
        t.rec(&format!("pair {name} again"), anon.post("/v1/devices", &json!({ "pairing_code": code, "device_id": device, "name": name })));
        (r.client(v["device_token"].as_str().unwrap()), v["token_id"].as_i64().unwrap())
    };
    let (a, _) = pair(&mut t, "00000000000000a1", "A");
    let (b, b_id) = pair(&mut t, "00000000000000b2", "B");
    t.rec("A status", a.get("/v1/status"));

    let ca = chain(dev(0xa1), 5);
    t.rec("A pushes a1@4-5 (a gap)", a.push(&ca[3..]));
    t.rec("A summary", a.get("/v1/summary"));
    let mut bad = ca[0].to_json();
    bad["cid"] = json!("00000000000000000000000000000000");
    let mut v2 = opaque(dev(0xa1), 1, None, vec![], b"x");
    v2.v = 2;
    v2.cid = v2.compute_cid();
    let mut changes: Vec<Value> = ca[..3].iter().map(|e| e.to_json()).collect();
    changes.extend([ca[0].to_json(), bad, v2.to_json(), json!(5)]);
    t.rec("A pushes a1@1-3, a duplicate, rejections", a.post("/v1/push", &json!({ "changes": changes })));
    t.rec("B summary", b.get("/v1/summary"));
    let mut page = Value::Null;
    for i in 1..=3 {
        let v = t.rec(&format!("B pull page {i}"), b.post("/v1/pull", &json!({ "have": [], "page": page, "limit": 2 })));
        page = v["page"].clone();
    }
    t.rec("B pushes b2@1-2", b.push(&chain(dev(0xb2), 2)));
    t.rec("A pulls since a1@5", a.post("/v1/pull", &json!({ "have": summary_to_json(&tip(&ca[4])) })));

    let snap = snapshot_json(&summary_to_json(&tip(&ca[2])), b"state at a1@3");
    let v = t.rec("A puts a snapshot", a.put("/v1/snapshots", &snap));
    let id = v["id"].clone();
    t.rec("A puts it again", a.put("/v1/snapshots", &snap));
    let mut wrong = snap.clone();
    wrong["sha256"] = json!(sha_hex(b"other"));
    t.rec("A puts a wrong hash", a.put("/v1/snapshots", &wrong));
    t.rec("B summary with a snapshot", b.get("/v1/summary"));
    t.rec("B gets the snapshot", b.get(&format!("/v1/snapshots/{id}")));
    t.rec("A compacts a1@1-2", a.post("/v1/compact", &json!({ "snapshot": id, "upto": summary_to_json(&tip(&ca[1])) })));
    t.rec("A compacts again", a.post("/v1/compact", &json!({ "snapshot": id, "upto": summary_to_json(&tip(&ca[1])) })));
    t.rec("A pulls everything", a.post("/v1/pull", &json!({ "have": summary_to_json(&Summary::new()) })));
    t.rec("A summary after compaction", a.get("/v1/summary"));

    let h = |s: &str| sha_hex(s.as_bytes());
    t.rec("A state hash", a.post("/v1/state-hash", &json!({ "covers_sha256": h("c"), "state_sha256": h("s1") })));
    t.rec("B state hash differs", b.post("/v1/state-hash", &json!({ "covers_sha256": h("c"), "state_sha256": h("s2") })));
    t.rec("A devices", a.get("/v1/devices"));
    t.rec("A tries to revoke B", a.delete(&format!("/v1/devices/{b_id}")));
    t.rec("B revokes itself", b.delete(&format!("/v1/devices/{b_id}")));
    t.rec("B summary after revocation", b.get("/v1/summary"));
    t.rec("A tries to revoke B again", a.delete(&format!("/v1/devices/{b_id}")));
    t.rec("A tries to revoke an unknown token", a.delete("/v1/devices/999999"));
    t.rec("A devices after revocation", a.get("/v1/devices"));
    t.rec("A gets an unknown snapshot", a.get("/v1/snapshots/999999"));
    t.rec("A pulls with limit 0", a.post("/v1/pull", &json!({ "have": [], "limit": 0 })));
    t.rec("A pushes 201 changes", a.push(&chain(dev(0xc3), 201)));
    t.steps
}

#[test]
fn the_scripted_sequence_matches_the_rust_relay() {
    let one = script();
    let two = script();
    assert_eq!(one, two, "the transcript is deterministic on two fresh relays of one target");
    let text = serde_json::to_string_pretty(&Value::Array(one.clone())).unwrap() + "\n";
    let bless = std::env::var("STOW_CONFORMANCE_BLESS").is_ok_and(|v| v == "1");
    if bless {
        assert_eq!(target().name(), "rust", "bless only from the Rust relay");
        std::fs::create_dir_all(std::path::Path::new(GOLDEN).parent().unwrap()).unwrap();
        std::fs::write(GOLDEN, &text).unwrap();
        loud(&format!("CONFORMANCE blessed {GOLDEN}"));
        return;
    }
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(GOLDEN).expect("the golden transcript (STOW_CONFORMANCE_BLESS=1 writes it)")).unwrap();
    let golden = golden.as_array().unwrap();
    assert_eq!(golden.len(), one.len(), "step count");
    for (g, o) in golden.iter().zip(&one) {
        assert_eq!(o, g, "step {}", g["step"]);
    }
}
