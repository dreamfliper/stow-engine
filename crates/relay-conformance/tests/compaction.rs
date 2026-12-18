//! `POST /v1/compact` (§12.8, §13.2): the relay drops the envelopes of the changes a snapshot covers and the
//! device found stable, and the snapshots that one covers or the caller names in `supersedes`; summaries and pulls
//! stay exact. Ported from `crates/relay/tests/compaction.rs` (without the on-disk size probe) plus `supersedes`, a partial
//! `upto`, idempotence and the request checks.

use serde_json::{Value, json};
use stow_todo::causal::{Summary, summary_to_json};
use stow_todo::change::{Op, SetValue};
use stow_todo::register::{EntityType, TextOp};
use stow_todo::replica::Replica;
use stow_relay_conformance::*;

const T0: u64 = 1_794_700_000_000;

/// `n` task creations with notes of about `notes` bytes each.
fn creations(prefix: &str, n: usize, notes: usize) -> Vec<Op> {
    (0..n)
        .map(|i| {
            let text = |t: String| SetValue::Text(TextOp { text: t, base: Default::default() });
            let v = [
                ("title".to_string(), text(format!("{prefix} task {i}"))),
                ("notes".to_string(), text(format!("{prefix}-{i} ").repeat(notes / 8 + 1))),
                ("bucket".to_string(), SetValue::Plain(json!({ "is_inbox": true, "is_someday": false, "scheduled_at": null, "project_id": null }))),
                ("life".to_string(), SetValue::Plain(json!({ "status": "open", "completed_at": null }))),
                ("deleted_at".to_string(), SetValue::Plain(Value::Null)),
                ("created_at".to_string(), SetValue::Plain(json!("2026-11-15T10:00:00.000Z"))),
                ("updated_at".to_string(), SetValue::Plain(json!("2026-11-15T10:00:00.000Z"))),
            ];
            Op::Set { t: EntityType::Task, id: format!("{prefix}{i}"), v: v.into_iter().collect() }
        })
        .collect()
}

fn usage(c: &Client) -> u64 {
    let (s, v) = c.get("/v1/status");
    assert_eq!(s, 200, "{v}");
    v["usage_bytes"].as_u64().unwrap()
}

#[test]
fn compaction_drops_stable_bodies_and_new_devices_still_converge() {
    let mut r = Relay::start();
    let (ca, _) = r.pair("00000000000000a1", "A");
    let (cb, _) = r.pair("00000000000000b2", "B");
    let (cc, _) = r.pair("00000000000000c3", "C");
    let o = HttpOpts::default();
    let mut a = Replica::new(dev(0xa1));
    let mut b = Replica::new(dev(0xb2));
    a.author(vec![Op::Hello], T0).unwrap();
    b.author(vec![Op::Hello], T0).unwrap();
    // 1,000 tasks in 20 changes, about 300 bytes of notes each; then 60 edits of 50 tasks' notes each (a log about
    // four times the size of the state).
    for k in 0..20 {
        a.author(creations(&format!("a{k}-"), 50, 300), T0 + 1 + k).unwrap();
    }
    for round in 0..60u64 {
        let k = round % 20;
        let ops = (0..50)
            .map(|i| {
                let id = format!("a{k}-{i}");
                let base = a.state().rows[&(EntityType::Task, id.clone())].text["notes"].iter().map(|v| v.stamp).collect();
                let text = format!("{id} edit {round} ").repeat(20);
                Op::Set { t: EntityType::Task, id, v: [("notes".to_string(), SetValue::Text(TextOp { text, base }))].into_iter().collect() }
            })
            .collect();
        a.author(ops, T0 + 30 + round).unwrap();
    }
    sync_http(&mut a, &ca, T0 + 100, &o);
    sync_http(&mut b, &cb, T0 + 100, &o);
    // B only read: its ack makes A's changes stable (§12.8).
    assert!(b.needs_ack(T0 + 200, 0));
    b.author(Vec::new(), T0 + 200).unwrap();
    sync_http(&mut b, &cb, T0 + 201, &o);
    sync_http(&mut a, &ca, T0 + 202, &o);
    // A collapses the notes history (GC-1) before it makes the snapshot, as the client does (checkpoint, then snapshot, then compaction).
    let (cuts, absent) = a.checkpoint_cuts();
    assert_eq!((cuts.len(), absent), (1000, 3000));
    a.author(vec![Op::Checkpoint { cuts }], T0 + 203).unwrap();
    sync_http(&mut a, &ca, T0 + 204, &o);
    sync_http(&mut b, &cb, T0 + 205, &o);
    assert!(b.needs_ack(T0 + 206, 0), "the checkpoint has ops");
    b.author(Vec::new(), T0 + 206).unwrap();
    sync_http(&mut b, &cb, T0 + 207, &o);
    sync_http(&mut a, &ca, T0 + 208, &o);
    let summary = ca.summary();
    let usage0 = usage(&ca);

    let (s, v) = ca.put("/v1/snapshots", &snapshot_body(&a));
    assert_eq!(s, 200, "{v}");
    let snap1 = v["id"].as_i64().unwrap();
    let upto = a.stable_frontier();
    assert_eq!(upto.len(), 2, "A's and B's chains are stable up to B's last ack: {upto:?}");
    let (s, v) = ca.post("/v1/compact", &json!({ "snapshot": snap1, "upto": summary_to_json(&upto) }));
    assert_eq!(s, 200, "{v}");
    // Every change is stable: B's last ack holds all of A's, and A holds all of B's.
    assert_eq!(v["pruned"], json!(a.index().len()), "every change is stable: {v}");
    assert_eq!(v["stored"], json!(0));
    assert_eq!(ca.summary(), summary, "the summary keeps the pruned headers");
    assert!(ca.pull_all(&Summary::new(), 1000).0.is_empty(), "nothing to send as changes: the snapshot covers them");
    let usage1 = usage(&ca);
    assert!(usage1 < usage0, "the relay stores less: {usage0} -> {usage1}");

    // A new device: the snapshot, then nothing more to pull; the same state as A.
    let mut c = Replica::new(dev(0xc3));
    sync_http(&mut c, &cc, T0 + 300, &o);
    assert_eq!(c.canonical_state(), a.canonical_state());
    // A pruned change pushed again is a duplicate.
    let old = a.held().values().find(|e| e.dseq == 2).unwrap().clone();
    assert_eq!(ca.push_ok(&[old]), ["duplicate"]);

    // Life goes on: B edits, everyone converges; a restart keeps the pruned headers.
    let t = "a0-0".to_string();
    let base = a.state().rows[&(EntityType::Task, t.clone())].text["notes"].iter().map(|v| v.stamp).collect();
    b.author(vec![Op::Set { t: EntityType::Task, id: t, v: [("notes".to_string(), SetValue::Text(TextOp { text: "edited".into(), base }))].into_iter().collect() }], T0 + 400)
        .unwrap();
    if need(Cap::Restart) {
        r.restart(false);
        assert_eq!(ca.summary(), summary, "the pruned headers survive a restart");
    }
    sync_http(&mut b, &cb, T0 + 500, &o);
    sync_http(&mut a, &ca, T0 + 500, &o);
    sync_http(&mut c, &cc, T0 + 500, &o);
    sync_http(&mut b, &cb, T0 + 500, &o);
    assert_eq!(a.canonical_state(), b.canonical_state());
    assert_eq!(a.canonical_state(), c.canonical_state());

    // A second compaction with a newer snapshot drops the first snapshot (it covers every tip of it).
    let (_, v) = ca.put("/v1/snapshots", &snapshot_body(&a));
    let snap2 = v["id"].as_i64().unwrap();
    let (s, v) = ca.post("/v1/compact", &json!({ "snapshot": snap2, "upto": summary_to_json(&a.stable_frontier()) }));
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["snapshots_dropped"], json!(1), "{v}");
    let (_, sv) = cb.get("/v1/summary");
    assert_eq!(sv["snapshots"].as_array().unwrap().iter().map(|x| x["id"].as_i64().unwrap()).collect::<Vec<_>>(), [snap2]);
    let mut d = Replica::new(dev(0xd4));
    sync_http(&mut d, &cc, T0 + 600, &o);
    assert_eq!(d.canonical_state(), a.canonical_state());

    // Bad requests.
    assert_eq!(ca.post("/v1/compact", &json!({ "snapshot": 9999, "upto": [] })).0, 404);
    assert_eq!(ca.post("/v1/compact", &json!({ "snapshot": snap2, "upto": "x" })).0, 400);
    assert_eq!(r.anon().post("/v1/compact", &json!({ "snapshot": snap2, "upto": [] })).0, 401);
}


fn put_snapshot(c: &Client, covers: &Summary, bytes: &[u8]) -> i64 {
    let (s, v) = c.put("/v1/snapshots", &snapshot_json(&summary_to_json(covers), bytes));
    assert_eq!(s, 200, "{v}");
    v["id"].as_i64().unwrap()
}

fn compact(c: &Client, body: Value) -> Value {
    let (s, v) = c.post("/v1/compact", &body);
    assert_eq!(s, 200, "{v}");
    v
}

#[test]
fn a_partial_upto_prunes_only_the_intersection() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let ca = chain(dev(0xa1), 6);
    a.push_ok(&ca);
    let summary = a.summary();
    let id = put_snapshot(&a, &tip(&ca[5]), b"state at a1@6");
    let v = compact(&a, json!({ "snapshot": id, "upto": summary_to_json(&tip(&ca[2])) }));
    assert_eq!((&v["pruned"], &v["stored"], &v["known"], &v["snapshots_dropped"]), (&json!(3), &json!(3), &json!(6), &json!(0)), "{v}");
    assert!(v["pruned_bytes"].as_u64().unwrap() > 0);
    assert_eq!(a.summary(), summary, "the summary keeps the pruned headers");
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, ca[3..], "a pull never sends a pruned change");
    assert_eq!(a.push_ok(&ca[1..2]), ["duplicate"], "a pruned change pushed again is a duplicate");
    // An upto beyond the snapshot prunes only what the snapshot covers.
    let id2 = put_snapshot(&a, &tip(&ca[3]), b"state at a1@4");
    let v = compact(&a, json!({ "snapshot": id2, "upto": summary_to_json(&tip(&ca[5])) }));
    assert_eq!((&v["pruned"], &v["stored"]), (&json!(1), &json!(2)), "{v}");
}

#[test]
fn compaction_is_idempotent() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let ca = chain(dev(0xa1), 4);
    a.push_ok(&ca);
    let old = put_snapshot(&a, &tip(&ca[1]), b"state at a1@2");
    let id = put_snapshot(&a, &tip(&ca[3]), b"state at a1@4");
    let body = json!({ "snapshot": id, "upto": summary_to_json(&tip(&ca[3])) });
    let first = compact(&a, body.clone());
    assert_eq!((&first["pruned"], &first["snapshots_dropped"], &first["stored"]), (&json!(4), &json!(1), &json!(0)), "{first}");
    let (summary, snaps, usage) = (a.summary(), a.snapshots(), a.status()["usage_bytes"].clone());
    let again = compact(&a, body);
    assert_eq!((&again["pruned"], &again["pruned_bytes"], &again["snapshots_dropped"]), (&json!(0), &json!(0), &json!(0)), "{again}");
    assert_eq!((&again["stored"], &again["known"]), (&first["stored"], &first["known"]));
    assert_eq!((a.summary(), a.snapshots(), a.status()["usage_bytes"].clone()), (summary, snaps, usage));
    // The dropped snapshot is gone.
    let (s, v) = a.get(&format!("/v1/snapshots/{old}"));
    assert_error(s, &v, 404, "NOT_FOUND");
}

#[test]
fn supersedes_drops_snapshots_the_relay_cannot_see_inside() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let ca = chain(dev(0xa1), 3);
    a.push_ok(&ca);
    // An older snapshot anchored on a chain the relay holds no headers of.
    let hidden = chain(dev(0xd9), 2);
    let old = put_snapshot(&a, &tip(&hidden[1]), b"old state");
    let mut covers = tip(&ca[2]);
    covers.extend(tip(&hidden[1]));
    let new = put_snapshot(&a, &covers, b"new state");
    // Its own covers include the old snapshot's tip, so the relay sees it is covered.
    let v = compact(&a, json!({ "snapshot": new, "upto": summary_to_json(&tip(&ca[2])) }));
    assert_eq!(v["snapshots_dropped"], 1, "{v}");
    // Now one the relay cannot see inside: covers a d8 tip that the new snapshot does not name.
    let d8 = chain(dev(0xd8), 1);
    let older = put_snapshot(&a, &tip(&d8[0]), b"d8 state");
    let newer = put_snapshot(&a, &tip(&ca[2]), b"newer state");
    let v = compact(&a, json!({ "snapshot": newer, "upto": summary_to_json(&tip(&ca[2])) }));
    let left: Vec<i64> = a.snapshots().iter().map(|s| s["id"].as_i64().unwrap()).collect();
    assert!(left.contains(&older), "not covered, not named: kept ({v})");
    // Named in supersedes: dropped. Unknown ids and the snapshot itself are ignored.
    let v = compact(&a, json!({ "snapshot": newer, "upto": [], "supersedes": [older, newer, 999_999] }));
    assert_eq!(v["snapshots_dropped"], 1, "{v}");
    let left: Vec<i64> = a.snapshots().iter().map(|s| s["id"].as_i64().unwrap()).collect();
    assert!(left.contains(&newer) && !left.contains(&older) && !left.contains(&old), "{left:?}");
    assert_eq!(a.get(&format!("/v1/snapshots/{older}")).0, 404);
    // Its anchor no longer counts: d8's tip is not advertised any more.
    assert!(!a.summary().contains_key(&dev(0xd8)), "{:?}", a.summary());
}

#[test]
fn compact_requests_are_validated() {
    let r = Relay::start();
    let (a, _) = r.pair("00000000000000a1", "A");
    let id = put_snapshot(&a, &Summary::new(), b"s");
    let (s, v) = a.post("/v1/compact", &json!({ "snapshot": id + 1000, "upto": [] }));
    assert_error(s, &v, 404, "NOT_FOUND");
    for body in [
        json!({ "snapshot": id, "upto": "x" }),
        json!({ "snapshot": id }),
        json!({ "snapshot": "x", "upto": [] }),
        json!({ "upto": [] }),
        json!({ "snapshot": id, "upto": [], "supersedes": "x" }),
        json!({ "snapshot": id, "upto": [], "supersedes": ["x"] }),
    ] {
        let (s, v) = a.post("/v1/compact", &body);
        assert_error(s, &v, 400, "BAD_REQUEST");
    }
    assert_eq!(compact(&a, json!({ "snapshot": id, "upto": [], "supersedes": null }))["pruned"], 0);
}
