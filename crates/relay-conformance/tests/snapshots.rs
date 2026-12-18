//! Snapshots (§13.2): upload, dedupe on `{covers, sha256}`, the hash check, listing in the summary, fetching, and
//! the anchors: a snapshot's `covers` tips close a chain the relay holds no headers of.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use stow_todo::causal::{Summary, summary_to_json};
use stow_todo::change::base64_encode;
use stow_relay_conformance::*;

#[test]
fn snapshots_are_stored_deduplicated_listed_and_fetched() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let (b, _) = r.pair("00000000000000b2", "B");
    let covers = json!([["00000000000000a1", 3, "5d41402abc4b2a76b9719d911017c592"]]);
    let snap = snapshot_json(&covers, b"opaque snapshot bytes");
    let body = snap["body"].as_str().unwrap().to_string();
    let (s, v) = a.put("/v1/snapshots", &snap);
    assert_eq!((s, v["status"].as_str()), (200, Some("stored")), "{v}");
    let id = v["id"].as_i64().expect("a snapshot id is an integer");
    let (s, v) = a.put("/v1/snapshots", &snap);
    assert_eq!((s, &v["status"], v["id"].as_i64()), (200, &json!("duplicate"), Some(id)), "{v}");
    // The same body with other covers is another snapshot.
    let other = snapshot_json(&json!([]), b"opaque snapshot bytes");
    let (_, v) = b.put("/v1/snapshots", &other);
    let id2 = v["id"].as_i64().unwrap();
    assert_ne!(id, id2);
    assert_eq!(v["status"], "stored");

    let list = b.snapshots();
    assert_eq!(list.len(), 2);
    let listed = list.iter().find(|x| x["id"] == id).unwrap();
    let ks: BTreeSet<&str> = listed.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(ks, BTreeSet::from(["id", "covers", "enc", "size", "sha256", "by", "created_at"]), "{listed}");
    assert_eq!(listed["covers"], covers);
    assert_eq!(listed["enc"], "json-v1");
    assert_eq!(listed["size"], json!(body.len()), "size is the body string's length");
    assert_eq!(listed["sha256"], snap["sha256"]);
    assert_eq!(listed["by"], "00000000000000a1", "by is the uploader's device id");
    assert_instant(&listed["created_at"]);
    assert_eq!(list.iter().find(|x| x["id"] == id2).unwrap()["by"], "00000000000000b2");

    let (s, got) = b.get(&format!("/v1/snapshots/{id}"));
    assert_eq!(s, 200);
    for k in ["id", "covers", "enc", "size", "sha256", "by", "created_at"] {
        assert_eq!(got[k], listed[k], "{k}");
    }
    assert_eq!(got["body"], json!(body));
    let (s, v) = b.get(&format!("/v1/snapshots/{}", id.max(id2) + 1000));
    assert_error(s, &v, 404, "NOT_FOUND");
}

#[test]
fn snapshot_uploads_are_validated() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let good = snapshot_json(&json!([]), b"x");
    let with = |k: &str, v: Value| {
        let mut s = good.clone();
        s[k] = v;
        s
    };
    let without = |k: &str| {
        let mut s = good.clone();
        s.as_object_mut().unwrap().remove(k);
        s
    };
    let wrong = with("sha256", json!(sha_hex(b"other")));
    let (s, v) = a.put("/v1/snapshots", &wrong);
    assert_error(s, &v, 400, "SHA256_MISMATCH");
    for bad in [
        with("covers", json!("x")),
        with("covers", json!([["zz", 1, "x"]])),
        without("covers"),
        with("enc", json!("")),
        with("enc", json!("e".repeat(33))),
        with("enc", json!("caf\u{e9}")),
        with("enc", json!(5)),
        with("body", json!(5)),
        without("body"),
        with("sha256", json!(sha_hex(b"x").to_uppercase())),
        with("sha256", json!("abc")),
        without("sha256"),
        json!([]),
    ] {
        let (s, v) = a.put("/v1/snapshots", &bad);
        assert_error(s, &v, 400, "BAD_REQUEST");
    }
    // The hash is over the body string's UTF-8 bytes; the body is never decoded (it need not be base64).
    let raw = "not base64 at all: é";
    let (s, v) = a.put("/v1/snapshots", &json!({ "covers": [], "enc": "e".repeat(32), "body": raw, "sha256": sha_hex(raw.as_bytes()) }));
    assert_eq!((s, &v["status"]), (200, &json!("stored")), "{v}");
}

#[test]
fn snapshot_anchors_close_chains_the_relay_holds_no_headers_of() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let d = dev(0xd9);
    // Changes 1-5 of d9 exist only inside a snapshot (pruned on some device before it ever pushed them).
    let hidden = chain(d, 5);
    let anchor = tip(&hidden[4]);
    let (s, v) = a.put("/v1/snapshots", &snapshot_json(&summary_to_json(&anchor), b"state up to d9@5"));
    assert_eq!(s, 200, "{v}");
    assert_eq!(a.summary(), anchor, "an anchor without headers is advertised");
    // The tail arrives: the anchor closes it.
    let tail = chain_from(d, 6, Some(hidden[4].cid), 2, "");
    a.push_ok(&tail);
    assert_eq!(a.summary(), tip(&tail[1]), "the tail is closed by the anchor");
    // Pulls: from nothing, the tail (the relay has nothing else of d9); from the anchor, the tail; from the tip, nothing.
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, tail);
    assert_eq!(a.pull_all(&anchor, 1000).0, tail);
    assert!(a.pull_all(&tip(&tail[1]), 1000).0.is_empty());
    // A gap above the anchor is still a gap.
    let e = dev(0xe5);
    let ce = chain(e, 4);
    let (s, _) = a.put("/v1/snapshots", &snapshot_json(&summary_to_json(&tip(&ce[0])), b"state up to e5@1"));
    assert_eq!(s, 200);
    a.push_ok(&ce[2..]);
    let sum = a.summary();
    assert_eq!(sum[&e].iter().copied().collect::<Vec<_>>(), [(1, ce[0].cid)], "e5@3-4 hang behind a missing e5@2");
    a.push_ok(&ce[1..2]);
    assert_eq!(a.summary()[&e].iter().copied().collect::<Vec<_>>(), [(4, ce[3].cid)]);
}

#[test]
fn a_large_snapshot_round_trips() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let bytes: Vec<u8> = (0..(6u32 << 20)).map(|i| (i % 251) as u8).collect();
    let snap = snapshot_json(&json!([]), &bytes);
    let (s, v) = a.put("/v1/snapshots", &snap);
    assert_eq!(s, 200, "{v}");
    let (_, got) = a.get(&format!("/v1/snapshots/{}", v["id"]));
    assert_eq!(got["body"].as_str().map(str::len), Some(base64_encode(&bytes).len()));
    assert_eq!(got["body"], snap["body"]);
}
