//! Replicas of `stow-todo` exchanging only through the real relay over HTTP converge (§3.4):
//! concurrent offline edits with a title conflict (split), notes merged three-way, completion and trash,
//! out-of-order and duplicated pushes, interrupted pushes and pulls, small pull pages, retirement, a late
//! joiner, a joiner from a relay snapshot, a fork (restored copy) with rotation, and a relay restart.

mod common;

use std::collections::BTreeMap;

use common::*;
use stow_engine::instant::format_instant;
use stow_todo::change::{Envelope, Op, SetValue};
use stow_todo::hlc::{DeviceId, Stamp};
use stow_todo::register::{EntityType, TextOp};
use stow_todo::replica::Replica;
use serde_json::{Value, json};

const T0: u64 = 1_794_700_000_000;

fn text(t: &str, base: &[Stamp]) -> SetValue {
    SetValue::Text(TextOp { text: t.to_string(), base: base.iter().copied().collect() })
}

fn plain(v: Value) -> SetValue {
    SetValue::Plain(v)
}

fn create_task(id: &str, title: &str, notes: &str, pt: u64) -> Op {
    let now = json!(format_instant(pt as i64));
    let v: BTreeMap<String, SetValue> = [
        ("title", text(title, &[])),
        ("notes", text(notes, &[])),
        ("bucket", plain(json!({ "is_inbox": true, "is_someday": false, "scheduled_at": null, "project_id": null }))),
        ("section_id", plain(Value::Null)),
        ("area_id", plain(Value::Null)),
        ("due_at", plain(Value::Null)),
        ("deleted_at", plain(Value::Null)),
        ("life", plain(json!({ "status": "open", "completed_at": null }))),
        ("created_at", plain(now.clone())),
        ("updated_at", plain(now)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    Op::Set { t: EntityType::Task, id: id.into(), v }
}

fn update(id: &str, fields: Vec<(&str, SetValue)>, pt: u64) -> Op {
    let mut v: BTreeMap<String, SetValue> = fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    v.insert("updated_at".into(), plain(json!(format_instant(pt as i64))));
    Op::Set { t: EntityType::Task, id: id.into(), v }
}

struct Dev {
    r: Replica,
    c: Client,
}

impl Dev {
    fn author(&mut self, ops: Vec<Op>, pt: u64) -> Envelope {
        self.r.author(ops, pt).expect("clock")
    }
}

fn device(relay: &Relay, n: u64, name: &str) -> Dev {
    let id = DeviceId::new(n).unwrap();
    let (c, _) = relay.pair(&id.to_string(), name);
    let mut r = Replica::new(id);
    r.author(vec![Op::Hello], T0).unwrap();
    Dev { r, c }
}

fn assert_converged(devs: &[&Dev]) {
    let first = devs[0].r.canonical_state();
    let p0 = devs[0].r.projection(Some("2026-11-16"));
    for d in &devs[1..] {
        assert!(d.r.canonical_state() == first, "canonical state differs: {} vs {}", d.r.device(), devs[0].r.device());
        assert!(d.r.projection(Some("2026-11-16")) == p0, "projection differs: {} vs {}", d.r.device(), devs[0].r.device());
    }
}

/// Full exchanges in a fixed order until nothing moves (twice around is enough for a star through the relay).
fn settle(devs: &mut [&mut Dev], pt: u64) {
    for _ in 0..3 {
        for d in devs.iter_mut() {
            sync_http(&mut d.r, &d.c, pt, &HttpOpts::default());
        }
    }
}

#[test]
fn three_devices_converge_through_the_relay() {
    let mut relay = Relay::start("conv", |_| {});
    let mut a = device(&relay, 0xa1, "Mac");
    let mut b = device(&relay, 0xb2, "iPhone");
    let mut c = device(&relay, 0xc3, "Android");
    let mut pt = T0 + 1_000;

    // A creates five tasks; everyone syncs (C with tiny pull pages).
    let created = a.author((1..=5).map(|i| create_task(&format!("t{i}"), &format!("Task {i}"), "line one\nline two\nline three\n", pt)).collect(), pt);
    let v0 = created.hlc;
    sync_http(&mut a.r, &a.c, pt, &HttpOpts::default());
    sync_http(&mut b.r, &b.c, pt, &HttpOpts::default());
    sync_http(&mut c.r, &c.c, pt, &HttpOpts { page_limit: Some(1), ..HttpOpts::default() });
    // One pass is not enough (A pulled before B and C pushed their hellos); a second pass is.
    for d in [&mut a, &mut b] {
        sync_http(&mut d.r, &d.c, pt, &HttpOpts::default());
    }
    assert_converged(&[&a, &b, &c]);
    assert_eq!(c.r.projection(None).tasks.len(), 5);

    // Offline, concurrently: A and B retitle t1 differently (a true conflict: split); A and C edit
    // non-adjacent lines of t2's notes (merged); B completes t3; C trashes t4; A edits t5 twice.
    pt += 1_000;
    a.author(vec![update("t1", vec![("title", text("Buy oat milk", &[v0]))], pt)], pt);
    a.author(vec![update("t2", vec![("notes", text("line ONE\nline two\nline three\n", &[v0]))], pt)], pt);
    let a5 = a.author(vec![update("t5", vec![("title", text("Task five", &[v0]))], pt)], pt);
    a.author(vec![update("t5", vec![("title", text("Task 5!", &[a5.hlc]))], pt + 10)], pt + 10);
    b.author(vec![update("t1", vec![("title", text("Buy soy milk", &[v0]))], pt + 1)], pt + 1);
    b.author(vec![update("t3", vec![("life", plain(json!({ "status": "done", "completed_at": format_instant(pt as i64) })))], pt + 1)], pt + 1);
    c.author(vec![update("t2", vec![("notes", text("line one\nline two\nline THREE\n", &[v0]))], pt + 2)], pt + 2);
    c.author(vec![update("t4", vec![("deleted_at", plain(json!(format_instant(pt as i64))))], pt + 2)], pt + 2);

    // Messy delivery: B pushes shuffled and twice; C's push is interrupted after one change and its pull
    // after one page; A pulls with pages of 2.
    pt += 1_000;
    sync_http(&mut b.r, &b.c, pt, &HttpOpts { shuffle: Some(7), duplicate: true, ..HttpOpts::default() });
    sync_http(&mut c.r, &c.c, pt, &HttpOpts { max_push: Some(1), max_pages: Some(1), page_limit: Some(1), ..HttpOpts::default() });
    sync_http(&mut a.r, &a.c, pt, &HttpOpts { page_limit: Some(2), shuffle: Some(3), ..HttpOpts::default() });
    sync_http(&mut c.r, &c.c, pt, &HttpOpts { shuffle: Some(11), ..HttpOpts::default() });
    // The relay restarts in the middle; nothing is lost.
    relay.restart();
    for d in [&mut a, &mut b, &mut c] {
        d.c = Client::new(&relay.url(), d.c.token.as_deref());
    }
    settle(&mut [&mut a, &mut b, &mut c], pt);
    assert_converged(&[&a, &b, &c]);

    let p = a.r.projection(Some("2026-11-16"));
    assert_eq!(p.copies.len(), 1, "the t1 title conflict split into one copy: {:?}", p.copies.keys());
    let titles: Vec<&str> = p.tasks.values().filter_map(|t| t["title"].as_str()).filter(|t| t.ends_with("milk")).collect();
    assert_eq!(titles.len(), 2, "both titles survive: {titles:?}");
    assert_eq!(p.tasks["t2"]["notes"], "line ONE\nline two\nline THREE\n", "notes merged three-way");
    assert_eq!(p.tasks["t3"]["status"], "done");
    assert!(p.tasks["t4"]["deleted_at"].is_string());
    assert_eq!(p.tasks["t5"]["title"], "Task 5!");

    // C is retired: A seals `retire {C}` and C's token is revoked (by C itself here; another device's token needs the
    // operator or a fresh sign-in). C's changes stay delivered everywhere.
    pt += 1_000;
    a.author(vec![Op::Retire { device: c.r.device() }], pt);
    let (_, v) = a.c.get("/v1/devices");
    let c_token = v["devices"].as_array().unwrap().iter().find(|d| d["device_id"] == c.r.device().to_string()).unwrap()["token_id"].as_i64().unwrap();
    assert_eq!(a.c.delete(&format!("/v1/devices/{c_token}")).0, 403, "a device token revokes only itself");
    assert_eq!(c.c.delete(&format!("/v1/devices/{c_token}")).0, 200);
    settle(&mut [&mut a, &mut b], pt);
    assert_eq!(c.c.get("/v1/summary").0, 401, "C can no longer reach the relay");
    assert_converged(&[&a, &b]);
    let members = a.r.projection(None).members;
    assert!(members.contains(&a.r.device()) && members.contains(&b.r.device()) && !members.contains(&c.r.device()), "{members:?}");
    assert!(a.r.projection(None).tasks["t4"]["deleted_at"].is_string(), "the retired device's edits stay");

    // A late joiner D with no data pulls everything and reaches the same state.
    let mut d = device(&relay, 0xd4, "iPad");
    sync_http(&mut d.r, &d.c, pt, &HttpOpts { page_limit: Some(3), ..HttpOpts::default() });
    settle(&mut [&mut a, &mut b, &mut d], pt);
    assert_converged(&[&a, &b, &d]);

    // A joiner from a snapshot: A uploads its snapshot; E joins it, then pulls the tail.
    let (s, v) = a.c.put("/v1/snapshots", &snapshot_body(&a.r));
    assert_eq!(s, 200, "{v}");
    let id = v["id"].as_i64().unwrap();
    pt += 1_000;
    b.author(vec![update("t5", vec![("due_at", plain(json!("2026-12-01")))], pt)], pt);
    sync_http(&mut b.r, &b.c, pt, &HttpOpts::default());
    let e_id = DeviceId::new(0xe5).unwrap();
    let (ec, _) = relay.pair(&e_id.to_string(), "Windows");
    let mut e = Dev { r: Replica::new(e_id), c: ec };
    let snap = fetch_snapshot(&e.c, id);
    e.r.join(&snap, pt).expect("snapshot joins");
    let tail = sync_http(&mut e.r, &e.c, pt, &HttpOpts::default());
    assert!(tail >= 1, "the tail after the snapshot is pulled");
    e.r.author(vec![Op::Hello], pt).unwrap();
    settle(&mut [&mut a, &mut b, &mut d, &mut e], pt);
    assert_converged(&[&a, &b, &d, &e]);
}

#[test]
fn a_restored_copy_forks_and_rotates_through_the_relay() {
    let relay = Relay::start("fork", |_| {});
    let mut a = device(&relay, 0xa1, "Mac");
    let mut b = device(&relay, 0xb2, "iPhone");
    let mut pt = T0 + 1_000;
    let created = a.author(vec![create_task("t1", "Plan trip", "", pt), create_task("t2", "Fix bike", "", pt)], pt);
    settle(&mut [&mut a, &mut b], pt);

    // The Mac's file is restored from a backup taken now: the copy keeps writing under the same id.
    let restored = a.r.clone();
    let (rc, _) = relay.pair(&a.r.device().to_string(), "Mac (restored)");
    let mut a2 = Dev { r: restored, c: rc };
    pt += 1_000;
    a.author(vec![update("t1", vec![("title", text("Plan trip to Kyoto", &[created.hlc]))], pt)], pt);
    a2.author(vec![update("t2", vec![("title", text("Fix bike brakes", &[created.hlc]))], pt + 5)], pt + 5);
    settle(&mut [&mut a, &mut a2, &mut b], pt);

    // The relay holds both branches: two tips for one device id.
    let tips = b.c.summary();
    assert_eq!(tips[&a.r.device()].len(), 2, "both branches are stored and advertised: {tips:?}");
    assert!(a.r.own_fork() && a2.r.own_fork(), "each copy sees its id forked");
    assert_converged(&[&a, &a2, &b]);
    let p = b.r.projection(None);
    assert_eq!((p.tasks["t1"]["title"].as_str(), p.tasks["t2"]["title"].as_str()), (Some("Plan trip to Kyoto"), Some("Fix bike brakes")));

    // The restored copy rotates to a new id (hello + retire old) and keeps working.
    pt += 1_000;
    a2.r.rotate(DeviceId::new(0xa9).unwrap(), pt).unwrap();
    a2.author(vec![update("t2", vec![("due_at", plain(json!("2026-12-24")))], pt)], pt);
    settle(&mut [&mut a, &mut a2, &mut b], pt);
    assert_converged(&[&a, &a2, &b]);
    assert!(!b.r.projection(None).members.contains(&a.r.device()), "the forked id is retired");
}

#[test]
fn a_relay_restored_from_an_older_backup_is_refilled_by_pushes() {
    let mut relay = Relay::start("restore", |_| {});
    let mut a = device(&relay, 0xa1, "Mac");
    let mut b = device(&relay, 0xb2, "iPhone");
    let mut pt = T0 + 1_000;
    a.author(vec![create_task("t1", "Buy milk", "", pt)], pt);
    settle(&mut [&mut a, &mut b], pt);
    let backup = stow_relay::db::backup(&relay.cfg.db_path(), &relay.cfg.backup_dir(), 5).unwrap();
    let before = a.c.summary();

    pt += 1_000;
    a.author(vec![create_task("t2", "Call Ann", "", pt)], pt);
    b.author(vec![create_task("t3", "Fix bike", "", pt + 1)], pt + 1);
    settle(&mut [&mut a, &mut b], pt);
    let full = a.c.summary();
    assert_ne!(before, full);

    // Replace the relay's database with the older backup.
    relay.stop();
    let db = relay.cfg.db_path();
    for ext in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{ext}", db.display()));
    }
    std::fs::copy(&backup, &db).unwrap();
    relay.restart_stopped();
    for d in [&mut a, &mut b] {
        d.c = Client::new(&relay.url(), d.c.token.as_deref());
    }
    assert_eq!(a.c.summary(), before, "the restored relay knows less");
    settle(&mut [&mut a, &mut b], pt);
    assert_eq!(a.c.summary(), full, "the devices pushed what it lacked");

    // A device that never saw the lost changes gets them from the refilled relay.
    let mut c = device(&relay, 0xc3, "iPad");
    settle(&mut [&mut a, &mut b, &mut c], pt);
    assert_converged(&[&a, &b, &c]);
    assert_eq!(c.r.projection(None).tasks.len(), 3);
}
