//! Compaction on the relay (`docs/spec.md` §12.8, §13.5): `POST /v1/compact` drops the envelopes of the
//! changes a snapshot covers and the device found stable, and the snapshots that one covers; the summary and the
//! pulls stay exact, a new device still converges (snapshot first), and a restart keeps all of it. Also the in-place
//! migration of a schema-1 database (a relay from before compaction) to schema 2.

mod common;

use common::*;
use stow_todo::causal::{Summary, summary_to_json};
use stow_todo::change::{Op, SetValue};
use stow_todo::register::{EntityType, TextOp};
use stow_todo::replica::Replica;
use serde_json::{Value, json};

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

fn vacuumed_size(r: &Relay) -> u64 {
    let dir = r.dir.join("size-probe");
    let p = stow_relay::db::backup(&r.cfg.db_path(), &dir, 1).unwrap();
    std::fs::metadata(p).unwrap().len()
}

#[test]
fn compaction_drops_stable_bodies_and_new_devices_still_converge() {
    let mut r = Relay::start("compact", |_| {});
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
    let (usage0, vac0) = (usage(&ca), vacuumed_size(&r));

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
    let (usage1, vac1) = (usage(&ca), vacuumed_size(&r));
    // The live file keeps its pages (SQLite reuses them; it shrinks at a VACUUM): the compact copy is the measure.
    println!("relay: {usage0} -> {usage1} bytes of envelopes and snapshots; VACUUM INTO copy {vac0} -> {vac1} bytes");
    assert!(vac1 < vac0, "the compacted database is smaller: {vac0} -> {vac1}");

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
    r.restart();
    let (ca, cb, cc) = (Client::new(&r.url(), ca.token.as_deref()), Client::new(&r.url(), cb.token.as_deref()), Client::new(&r.url(), cc.token.as_deref()));
    assert_eq!(ca.summary(), summary, "the pruned headers survive a restart");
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
    assert_eq!(Client::new(&r.url(), None).post("/v1/compact", &json!({ "snapshot": snap2, "upto": [] })).0, 401);
}

#[test]
fn a_schema_1_database_is_migrated_in_place() {
    let dir = temp_dir("migrate");
    let cfg = test_config(&dir);
    std::fs::create_dir_all(&cfg.data_dir).unwrap();
    let token = "migrated-device-token";
    let ca = chain(dev(0xa1), 5);
    {
        // The database as a schema-1 relay leaves it.
        let conn = rusqlite::Connection::open(cfg.db_path()).unwrap();
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0)).unwrap();
        assert_eq!(mode, "wal");
        conn.execute_batch(stow_relay::db::SCHEMA_1).unwrap();
        conn.execute_batch(
            "INSERT INTO meta (key, value) VALUES ('relay_id', 'feedfacefeedface'), ('schema_version', '1');
             INSERT INTO accounts (id, name, created_at) VALUES (1, 'personal', '2026-11-16T00:00:00.000Z');
             PRAGMA user_version = 1;",
        )
        .unwrap();
        use sha2::Digest;
        conn.execute(
            "INSERT INTO tokens (token_sha256, account_id, device_id, name, created_at) VALUES (?1, 1, '00000000000000a1', 'A', '2026-11-16T00:00:00.000Z')",
            [sha2::Sha256::digest(token.as_bytes()).to_vec()],
        )
        .unwrap();
        for e in &ca {
            conn.execute(
                "INSERT INTO changes (account_id, cid, device_id, dseq, prev, envelope, received_at) VALUES (1, ?1, ?2, ?3, ?4, ?5, '2026-11-16T00:00:00.000Z')",
                rusqlite::params![e.cid.to_string(), e.device.to_string(), e.dseq as i64, e.prev.map(|c| c.to_string()), e.to_line().as_bytes()],
            )
            .unwrap();
        }
    }
    let r = Relay::start_with(dir, cfg);
    let a = Client::new(&r.url(), Some(token));
    let (s, st) = a.get("/v1/status");
    assert_eq!(s, 200, "the old token still works: {st}");
    assert_eq!(st["relay_id"], "feedfacefeedface");
    let tips: Summary = [(dev(0xa1), [(5, ca[4].cid)].into_iter().collect())].into_iter().collect();
    assert_eq!(a.summary(), tips);
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, ca);
    {
        let conn = rusqlite::Connection::open(r.cfg.db_path()).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        let meta: String = conn.query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |row| row.get(0)).unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM pruned_changes", [], |row| row.get(0)).unwrap();
        assert_eq!((v, meta.as_str(), n), (2, "2", 0));
    }
    // Compaction works on the migrated database (opaque bodies: the relay never reads them).
    let body = stow_todo::change::base64_encode(b"opaque snapshot");
    let sha: String = { use sha2::Digest; sha2::Sha256::digest(body.as_bytes()).iter().map(|b| format!("{b:02x}")).collect() };
    let covers = summary_to_json(&tips);
    let (_, v) = a.put("/v1/snapshots", &json!({ "covers": covers, "enc": "aead-v1+json-v1", "body": body, "sha256": sha }));
    let id = v["id"].as_i64().unwrap();
    let upto: Summary = [(dev(0xa1), [(3, ca[2].cid)].into_iter().collect())].into_iter().collect();
    let (s, v) = a.post("/v1/compact", &json!({ "snapshot": id, "upto": summary_to_json(&upto) }));
    assert_eq!((s, &v["pruned"], &v["stored"]), (200, &json!(3), &json!(2)), "{v}");
    assert_eq!(a.pull_all(&Summary::new(), 1000).0, ca[3..].to_vec(), "the two changes above `upto` are still sent");
    assert_eq!(a.summary(), tips);
}
