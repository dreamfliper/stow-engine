//! The merged state (`docs/spec.md` §2 "State", §5.1, §7.1, §7.7, §7.8, §4.6): register heads with
//! dots, text versions, tombstones, cleared marks, hellos, retires and checkpoints, and how a delivered change's
//! ops are applied to it. Nothing here decides a split, a repair or a mark: those are projections
//! (`project.rs`).
//!
//! Applying ops commutes for concurrent changes: a plain write removes only the heads in its own causal past,
//! and everything else is a grow-only set. So, under causal delivery, the state is a function of the delivered
//! set (SY1). The canonical JSON (`to_json`) is what replicas compare byte for byte (P1).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::causal::Past;
use super::change::{Body, Cid, Cut, Header, Op, SetValue};
#[cfg(test)]
use super::change::Envelope;
use super::hlc::{DeviceId, Stamp};
use super::register::{Head, Heads, PositionKey, RelationKey, TextVersion, Tombstone};
use super::schema::{Kind, Schema, Slot};

/// One row's registers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Row {
    /// Plain registers of the catalogue (`lww`, `max`, `once`), by name.
    pub regs: BTreeMap<String, Heads>,
    /// Text versions of `title` / `notes`, by register name.
    pub text: BTreeMap<String, BTreeSet<TextVersion>>,
    /// Registers this rules version does not know, kept as `lww` (SY48).
    pub x: BTreeMap<String, Heads>,
}

impl Row {
    pub fn is_empty(&self) -> bool {
        self.regs.is_empty() && self.text.is_empty() && self.x.is_empty()
    }

    /// A register an earlier build did not know and kept in `x` (SY48) that this build's catalogue has (a plain
    /// one) moves to `regs`, so a device that received it before its upgrade shows it
    /// and holds the state a device that received it after holds. Heads written to both are joined. Every reader of
    /// a stored row calls this.
    pub fn adopt_known<S: Schema>(&mut self, t: S::Entity) {
        if self.x.is_empty() {
            return;
        }
        let known: Vec<String> = self.x.keys().filter(|k| S::slot(t, k) == Some(Slot::Plain)).cloned().collect();
        for k in known {
            let Some(h) = self.x.remove(&k) else { continue };
            let into = self.regs.entry(k).or_default();
            for head in h.iter() {
                into.insert(head.clone());
            }
        }
    }
}

pub type EntityKey<S> = (<S as Schema>::Entity, String);

#[derive(Debug, Clone, PartialEq)]
pub struct State<S: Schema> {
    pub rows: BTreeMap<EntityKey<S>, Row>,
    pub relations: BTreeMap<RelationKey<S>, Heads>,
    pub positions: BTreeMap<PositionKey<S>, Heads>,
    pub tombstones: BTreeMap<EntityKey<S>, BTreeSet<Tombstone<S>>>,
    /// `(task, mark id)`: the removal half of the marks' two-phase set (SP41).
    pub cleared: BTreeSet<(String, Stamp)>,
    pub hellos: BTreeMap<DeviceId, BTreeSet<Cid>>,
    pub retired: BTreeMap<DeviceId, BTreeSet<Cid>>,
    /// Delivered checkpoints and their cuts (GC-1). Kept forever (§12.8): a version that arrives later (a snapshot
    /// from a replica that never saw the checkpoint) is collapsed by the same cuts.
    pub checkpoints: BTreeMap<Cid, Vec<Cut<S>>>,
}

impl<S: Schema> Default for State<S> {
    fn default() -> Self {
        State {
            rows: BTreeMap::new(),
            relations: BTreeMap::new(),
            positions: BTreeMap::new(),
            tombstones: BTreeMap::new(),
            cleared: BTreeSet::new(),
            hellos: BTreeMap::new(),
            retired: BTreeMap::new(),
            checkpoints: BTreeMap::new(),
        }
    }
}

impl<S: Schema> State<S> {
    /// Applies the ops of a delivered change. `index` already contains `h` (so `in_past(dot, h.cid)` is the
    /// causal test of SY37 against this change).
    pub fn apply(&mut self, h: &Header, body: &Body<S>, index: &dyn Past) {
        let w = h.cid;
        let past = |d: &Cid| index.in_past(d, &w);
        for op in &body.ops {
            match op {
                // An empty `set` writes nothing and creates no row (rows are never empty, so joins agree).
                Op::Set { v, .. } if v.is_empty() => {}
                Op::Set { t, id, v } => {
                    let row = self.rows.entry((*t, id.clone())).or_default();
                    for (name, value) in v {
                        match (S::slot(*t, name), value) {
                            (Some(Slot::Text), SetValue::Text(op)) => {
                                row.text.entry(name.clone()).or_default().insert(TextVersion {
                                    stamp: h.hlc,
                                    text: op.text.clone(),
                                    parents: op.base.clone(),
                                    dot: w,
                                });
                            }
                            (Some(_), SetValue::Plain(p)) => {
                                row.regs.entry(name.clone()).or_default().apply(Head { value: p.clone(), stamp: h.hlc, dot: w }, past);
                            }
                            (None, SetValue::Plain(p)) => {
                                row.x.entry(name.clone()).or_default().apply(Head { value: p.clone(), stamp: h.hlc, dot: w }, past);
                            }
                            // Op::from_json never produces these combinations.
                            _ => {}
                        }
                    }
                }
                Op::Rel { key, v } => self.relations.entry(key.clone()).or_default().apply(Head { value: v.clone(), stamp: h.hlc, dot: w }, past),
                Op::Pos { key, v } => {
                    let value = v.clone().map(Value::String).unwrap_or(Value::Null);
                    self.positions.entry(key.clone()).or_default().apply(Head { value, stamp: h.hlc, dot: w }, past);
                }
                Op::Purge { t, id, successor } => {
                    self.tombstones.entry((*t, id.clone())).or_default().insert(Tombstone {
                        t: *t,
                        id: id.clone(),
                        stamp: h.hlc,
                        dot: w,
                        successor: successor.clone(),
                    });
                }
                Op::Clear { task, mark } => {
                    self.cleared.insert((task.clone(), *mark));
                }
                Op::Hello => {
                    self.hellos.entry(h.device).or_default().insert(w);
                }
                Op::Retire { device } => {
                    self.retired.entry(*device).or_default().insert(w);
                }
                Op::Checkpoint { cuts } => {
                    self.checkpoints.entry(w).or_default().extend(cuts.iter().cloned());
                }
            }
        }
    }

    /// The state-based join (§3.4): multi-value heads join as `DotFun`; everything else is a union.
    /// `covered_self` / `covered_other` = the delivered sets the two states were computed from.
    pub fn join(&self, other: &State<S>, covered_self: &dyn Fn(&Cid) -> bool, covered_other: &dyn Fn(&Cid) -> bool) -> State<S> {
        fn join_map<K: Ord + Clone>(
            a: &BTreeMap<K, Heads>,
            b: &BTreeMap<K, Heads>,
            cs: &dyn Fn(&Cid) -> bool,
            co: &dyn Fn(&Cid) -> bool,
        ) -> BTreeMap<K, Heads> {
            let empty = Heads::default();
            let keys: BTreeSet<&K> = a.keys().chain(b.keys()).collect();
            let mut out = BTreeMap::new();
            for k in keys {
                let j = a.get(k).unwrap_or(&empty).join(b.get(k).unwrap_or(&empty), cs, co);
                if !j.is_empty() {
                    out.insert(k.clone(), j);
                }
            }
            out
        }
        let mut rows = BTreeMap::new();
        let keys: BTreeSet<&EntityKey<S>> = self.rows.keys().chain(other.rows.keys()).collect();
        let empty = Row::default();
        for k in keys {
            let (a, b) = (self.rows.get(k).unwrap_or(&empty), other.rows.get(k).unwrap_or(&empty));
            let mut text = a.text.clone();
            for (f, vs) in &b.text {
                text.entry(f.clone()).or_default().extend(vs.iter().cloned());
            }
            let row = Row { regs: join_map(&a.regs, &b.regs, covered_self, covered_other), text, x: join_map(&a.x, &b.x, covered_self, covered_other) };
            if !row.is_empty() {
                rows.insert(k.clone(), row);
            }
        }
        let mut tombstones = self.tombstones.clone();
        for (k, ts) in &other.tombstones {
            tombstones.entry(k.clone()).or_default().extend(ts.iter().cloned());
        }
        let union = |a: &BTreeMap<DeviceId, BTreeSet<Cid>>, b: &BTreeMap<DeviceId, BTreeSet<Cid>>| {
            let mut out = a.clone();
            for (d, cs) in b {
                out.entry(*d).or_default().extend(cs.iter().copied());
            }
            out
        };
        State {
            rows,
            relations: join_map(&self.relations, &other.relations, covered_self, covered_other),
            positions: join_map(&self.positions, &other.positions, covered_self, covered_other),
            tombstones,
            cleared: self.cleared.union(&other.cleared).cloned().collect(),
            hellos: union(&self.hellos, &other.hellos),
            retired: union(&self.retired, &other.retired),
            checkpoints: {
                let mut c = self.checkpoints.clone();
                for (k, v) in &other.checkpoints {
                    c.entry(*k).or_insert_with(|| v.clone());
                }
                c
            },
        }
    }

    /// GC-2: removes the text versions the checkpoints make absent: a version of a cut's register whose change is
    /// in the checkpoint's causal past and whose stamp is below the cut's. `only` = one checkpoint (just delivered),
    /// `None` = all of them (after a join, whose other side may carry versions some checkpoint here already
    /// collapsed). Absence is a function of the delivered set (the checkpoint's presence), so applying it at any
    /// time gives the same state (GC-4: concurrent checkpoints collapse the union). Returns how many versions went.
    pub fn collapse(&mut self, index: &dyn Past, only: Option<&Cid>) -> usize {
        let mut gone = 0;
        let cps: Vec<(&Cid, &Vec<Cut<S>>)> = match only {
            Some(c) => self.checkpoints.get_key_value(c).into_iter().collect(),
            None => self.checkpoints.iter().collect(),
        };
        for (c, cuts) in cps {
            for cut in cuts {
                let Some(row) = self.rows.get_mut(&(cut.t, cut.id.clone())) else { continue };
                let Some(vs) = row.text.get_mut(cut.field.as_str()) else { continue };
                let before = vs.len();
                vs.retain(|v| !(v.stamp < cut.stamp && index.in_past(&v.dot, c)));
                gone += before - vs.len();
                if vs.is_empty() {
                    row.text.remove(cut.field.as_str());
                    if row.is_empty() {
                        self.rows.remove(&(cut.t, cut.id.clone()));
                    }
                }
            }
        }
        gone
    }

    pub fn is_dead(&self, t: S::Entity, id: &str) -> bool {
        self.tombstones.contains_key(&(t, id.to_string()))
    }

    /// Canonical JSON: every collection in key order, heads and versions in their set order.
    pub fn to_json(&self) -> Value {
        let heads_map = |m: &BTreeMap<String, Heads>| -> Value { Value::Object(m.iter().map(|(k, h)| (k.clone(), h.to_json())).collect::<Map<_, _>>()) };
        let rows: Vec<Value> = self
            .rows
            .iter()
            .map(|((t, id), r)| {
                let tx: Map<String, Value> =
                    r.text.iter().map(|(f, vs)| (f.clone(), Value::Array(vs.iter().map(TextVersion::to_json).collect()))).collect();
                json!({ "t": t.as_str(), "id": id, "r": heads_map(&r.regs), "tx": Value::Object(tx), "x": heads_map(&r.x) })
            })
            .collect();
        let relations: Vec<Value> = self
            .relations
            .iter()
            .map(|(k, h)| json!({ "r": k.relation.as_str(), "owner": k.owner, "tag": k.tag, "h": h.to_json() }))
            .collect();
        let positions: Vec<Value> = self
            .positions
            .iter()
            .map(|(k, h)| json!({ "list": k.list_id, "et": k.entity_type.as_str(), "eid": k.entity_id, "h": h.to_json() }))
            .collect();
        let tombstones: Vec<Value> = self
            .tombstones
            .iter()
            .map(|((t, id), ps)| {
                let purges: Vec<Value> = ps.iter().map(|p| json!([p.stamp.to_string(), p.dot.to_string(), p.successor_json()])).collect();
                json!({ "t": t.as_str(), "id": id, "purges": purges })
            })
            .collect();
        let devset = |m: &BTreeMap<DeviceId, BTreeSet<Cid>>| -> Value {
            Value::Object(m.iter().map(|(d, cs)| (d.to_string(), Value::Array(cs.iter().map(|c| Value::String(c.to_string())).collect()))).collect())
        };
        json!({
            "rows": rows,
            "relations": relations,
            "positions": positions,
            "tombstones": tombstones,
            "cleared": self.cleared.iter().map(|(t, m)| json!({ "task": t, "mark": m.to_string() })).collect::<Vec<_>>(),
            "hellos": devset(&self.hellos),
            "retired": devset(&self.retired),
            // `[cid, [cut, ...]]` pairs: the empty form stays `[]`, as before rules 3.
            "checkpoints": self.checkpoints.iter().map(|(c, cuts)| json!([c.to_string(), cuts.iter().map(Cut::to_json).collect::<Vec<_>>()])).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(v: &Value) -> Option<State<S>> {
        let mut s = State::default();
        let heads_map = |v: &Value| -> Option<BTreeMap<String, Heads>> {
            let mut out = BTreeMap::new();
            for (k, h) in v.as_object()? {
                out.insert(k.clone(), Heads::from_json(h)?);
            }
            Some(out)
        };
        for r in v.get("rows")?.as_array()? {
            let t = <S::Entity>::parse(r.get("t")?.as_str()?)?;
            let id = r.get("id")?.as_str()?.to_string();
            let mut text = BTreeMap::new();
            for (f, vs) in r.get("tx")?.as_object()? {
                let mut set = BTreeSet::new();
                for x in vs.as_array()? {
                    set.insert(TextVersion::from_json(x)?);
                }
                text.insert(f.clone(), set);
            }
            let mut row = Row { regs: heads_map(r.get("r")?)?, text, x: heads_map(r.get("x")?)? };
            row.adopt_known::<S>(t);
            s.rows.insert((t, id), row);
        }
        for r in v.get("relations")?.as_array()? {
            let key = RelationKey {
                relation: <S::Relation>::parse(r.get("r")?.as_str()?)?,
                owner: r.get("owner")?.as_str()?.into(),
                tag: r.get("tag")?.as_str()?.into(),
            };
            s.relations.insert(key, Heads::from_json(r.get("h")?)?);
        }
        for p in v.get("positions")?.as_array()? {
            let key = PositionKey {
                list_id: p.get("list")?.as_str()?.into(),
                entity_type: <S::Entity>::parse(p.get("et")?.as_str()?)?,
                entity_id: p.get("eid")?.as_str()?.into(),
            };
            s.positions.insert(key, Heads::from_json(p.get("h")?)?);
        }
        for t in v.get("tombstones")?.as_array()? {
            let et = <S::Entity>::parse(t.get("t")?.as_str()?)?;
            let id = t.get("id")?.as_str()?.to_string();
            let mut set = BTreeSet::new();
            for p in t.get("purges")?.as_array()? {
                let a = p.as_array().filter(|a| a.len() == 3)?;
                let successor = match &a[2] {
                    Value::Null => None,
                    o => Some((<S::Entity>::parse(o.get("t")?.as_str()?)?, o.get("id")?.as_str()?.to_string())),
                };
                set.insert(Tombstone { t: et, id: id.clone(), stamp: Stamp::parse(a[0].as_str()?)?, dot: Cid::parse(a[1].as_str()?)?, successor });
            }
            s.tombstones.insert((et, id), set);
        }
        for c in v.get("cleared")?.as_array()? {
            s.cleared.insert((c.get("task")?.as_str()?.to_string(), Stamp::parse(c.get("mark")?.as_str()?)?));
        }
        let devset = |v: &Value| -> Option<BTreeMap<DeviceId, BTreeSet<Cid>>> {
            let mut out = BTreeMap::new();
            for (d, cs) in v.as_object()? {
                let mut set = BTreeSet::new();
                for c in cs.as_array()? {
                    set.insert(Cid::parse(c.as_str()?)?);
                }
                out.insert(DeviceId::parse(d)?, set);
            }
            Some(out)
        };
        s.hellos = devset(v.get("hellos")?)?;
        s.retired = devset(v.get("retired")?)?;
        for e in v.get("checkpoints")?.as_array()? {
            match e {
                // Before rules 3: a bare checkpoint id, with no cuts (no build ever wrote one).
                Value::String(c) => {
                    s.checkpoints.insert(Cid::parse(c)?, Vec::new());
                }
                _ => {
                    let a = e.as_array().filter(|a| a.len() == 2)?;
                    let cuts = a[1].as_array()?.iter().map(Cut::from_json).collect::<Option<Vec<_>>>()?;
                    s.checkpoints.insert(Cid::parse(a[0].as_str()?)?, cuts);
                }
            }
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::super::register::TextOp;
    use super::*;
    use crate::testkit::{EntityKey, EntityType, Keys, Op, Relation, Replica, State, TextField};

    /// The parts of `s` that `k` names (`keep`) or all the others; the membership sets and the checkpoint list are
    /// not keyed and stay in the named part.
    fn part(s: &State, k: &Keys, keep: bool) -> State {
        let row = |key: &EntityKey| (k.rows.contains(key) || k.registers_cut.iter().any(|(t, id, _)| (*t, id) == (key.0, &key.1))) == keep;
        State {
            rows: s.rows.iter().filter(|(key, _)| row(key)).map(|(a, b)| (a.clone(), b.clone())).collect(),
            relations: s.relations.iter().filter(|(key, _)| k.relations.contains(key) == keep).map(|(a, b)| (a.clone(), b.clone())).collect(),
            positions: s.positions.iter().filter(|(key, _)| k.positions.contains(key) == keep).map(|(a, b)| (a.clone(), b.clone())).collect(),
            tombstones: s.tombstones.iter().filter(|(key, _)| k.tombstones.contains(key) == keep).map(|(a, b)| (a.clone(), b.clone())).collect(),
            cleared: s.cleared.iter().filter(|(task, _)| k.cleared_tasks.contains(task) == keep).cloned().collect(),
            hellos: if keep { s.hellos.clone() } else { BTreeMap::new() },
            retired: if keep { s.retired.clone() } else { BTreeMap::new() },
            checkpoints: if keep { s.checkpoints.clone() } else { BTreeMap::new() },
        }
    }

    fn set(id: &str, name: &str, v: SetValue) -> Op {
        Op::Set { t: EntityType::Task, id: id.into(), v: BTreeMap::from([(name.to_string(), v)]) }
    }

    fn text(s: &str, base: &[Stamp]) -> SetValue {
        SetValue::Text(TextOp { text: s.into(), base: base.iter().copied().collect() })
    }

    /// Delivers `env` on `r` and checks that the change wrote exactly the parts its `Op::keys` name: applying it
    /// to those parts alone gives those parts of the result, and every other part is as it was.
    fn deliver_checked(r: &mut Replica, env: &Envelope, ctx: &str) {
        let body = env.decode_body().unwrap().unwrap();
        let keys = Keys::of(&body.ops);
        let before = r.state().clone();
        assert_eq!(r.receive([env.clone()], env.hlc.l()).delivered, 1, "{ctx}");
        let after = r.state();
        assert_eq!(part(&before, &keys, false), part(after, &keys, false), "{ctx}: a part outside the keys changed");
        let mut sub = part(&before, &keys, true);
        sub.apply(&env.header(), &body, r.log());
        if body.ops.iter().any(|o| matches!(o, Op::Checkpoint { cuts } if !cuts.is_empty())) {
            sub.collapse(r.log(), Some(&env.cid));
        }
        assert_eq!(sub, part(after, &keys, true), "{ctx}: applying to the named parts alone");
        assert_ne!(&before, after, "{ctx}: the change wrote something");
    }

    #[test]
    fn replicas_with_a_codec_converge_and_one_without_it_holds_the_changes() {
        use crate::replica::HeldStatus;
        use crate::testkit::Flip;
        use std::sync::Arc;
        let dev = |n| DeviceId::new(n).unwrap();
        let (mut a, mut b, mut c): (Replica, Replica, Replica) = (Replica::new(dev(1)), Replica::new(dev(2)), Replica::new(dev(3)));
        // Device 1 wrote before it had a codec: that change stays json-v1 and is read by all.
        let e0 = a.author(vec![Op::Hello, set("t1", "title", text("one", &[]))], 10).unwrap();
        a.set_codec(Some(Arc::new(Flip(1))));
        b.set_codec(Some(Arc::new(Flip(1))));
        let e1 = a.author(vec![set("t1", "title", text("two", &[e0.hlc]))], 20).unwrap();
        assert_eq!((e0.enc.as_str(), e1.enc.as_str()), ("json-v1", "flip-v1+json-v1"));
        assert_eq!(b.receive([e1.clone(), e0.clone()], 30).delivered, 2);
        let f1 = b.author(vec![Op::Hello, set("t2", "title", text("other", &[]))], 40).unwrap();
        assert_eq!(a.receive([f1.clone()], 50).delivered, 1);
        assert_eq!(a.canonical_state(), b.canonical_state());
        assert!(a.needs_ack(60 + 1000, 1000), "a change with ops of device 2 is not acknowledged yet");
        // Device 3 has no codec: it delivers the json-v1 change, holds the others (the second waits behind the
        // first, which it depends on) and still forwards them.
        assert_eq!(c.receive([e0.clone(), e1.clone(), f1.clone()], 60).delivered, 1);
        assert_eq!((c.status(&e1.cid), c.status(&f1.cid)), (Some(HeldStatus::Unsupported), Some(HeldStatus::Buffered)));
        assert_eq!(c.error(&e1.cid), None);
        // Given the codec later, it delivers what it held.
        c.set_codec(Some(Arc::new(Flip(1))));
        assert_eq!(c.status(&e1.cid), Some(HeldStatus::Unsupported));
        assert_eq!(c.reoffer(65), 2);
        assert_eq!(c.canonical_state(), a.canonical_state());
        let mut c = Replica::new(dev(3));
        c.receive([e0.clone(), e1.clone(), f1.clone()], 60);
        let mut d: Replica = Replica::new(dev(4));
        d.set_codec(Some(Arc::new(Flip(1))));
        assert_eq!(d.receive(c.missing_for(&d.summary()).changes, 70).delivered, 3);
        assert_eq!(d.canonical_state(), a.canonical_state());
    }

    #[test]
    fn a_change_writes_exactly_the_parts_its_keys_name() {
        use super::super::register::{PositionKey, RelationKey};
        let dev = |n| DeviceId::new(n).unwrap();
        let (mut a, mut b, mut c) = (Replica::new(dev(1)), Replica::new(dev(2)), Replica::new(dev(3)));
        let rel = RelationKey { relation: Relation::TaskTags, owner: "t1".into(), tag: "g1".into() };
        let pos = PositionKey { list_id: "inbox".into(), entity_type: EntityType::Task, entity_id: "t1".into() };
        let mut sent = Vec::new();
        // Device 1: a task with two title versions, a relation, a position, an unknown register, another task.
        let e1 = a.author(vec![Op::Hello, set("t1", "title", text("one", &[])), set("t2", "title", text("other", &[]))], 10).unwrap();
        let e2 = a
            .author(
                vec![
                    set("t1", "title", text("two", &[e1.hlc])),
                    set("t1", "deleted_at", SetValue::Plain(Value::Null)),
                    set("t1", "zz", SetValue::Plain(json!(1))),
                    Op::Rel { key: rel.clone(), v: json!({ "position": "a0" }) },
                    Op::Pos { key: pos.clone(), v: Some("a0".into()) },
                ],
                20,
            )
            .unwrap();
        sent.extend([e1.clone(), e2.clone()]);
        // Device 2, concurrently: the same registers (so heads of both sides stay), a purge with a successor, a clear.
        let f1 = b
            .author(
                vec![
                    Op::Hello,
                    set("t1", "deleted_at", SetValue::Plain(json!("2026-01-01T00:00:00.000Z"))),
                    Op::Rel { key: rel.clone(), v: Value::Null },
                    Op::Pos { key: pos.clone(), v: None },
                    Op::Purge { t: EntityType::Task, id: "t2".into(), successor: Some((EntityType::Project, "p1".into())) },
                    Op::Clear { task: "t1".into(), mark: e1.hlc },
                    Op::Set { t: EntityType::Task, id: "t9".into(), v: BTreeMap::new() },
                ],
                15,
            )
            .unwrap();
        sent.push(f1.clone());
        // Device 1 sees device 2, overwrites what it saw, cuts the title below its second version, and retires 2.
        a.receive([f1.clone()], 30);
        let e3 = a
            .author(
                vec![
                    set("t1", "deleted_at", SetValue::Plain(Value::Null)),
                    Op::Rel { key: rel.clone(), v: json!({ "position": "a1" }) },
                    Op::Checkpoint { cuts: vec![Cut { t: EntityType::Task, id: "t1".into(), field: TextField::Title, stamp: e2.hlc }] },
                    Op::Retire { device: dev(2) },
                ],
                40,
            )
            .unwrap();
        sent.push(e3);
        // A third device takes them one by one, in an order that keeps device 2's change concurrent with e1, e2.
        for (i, env) in sent.iter().enumerate() {
            deliver_checked(&mut c, env, &format!("change {i}"));
        }
        assert_eq!(c.canonical_state(), a.canonical_state());
        assert_eq!(c.state().rows[&(EntityType::Task, "t1".to_string())].text["title"].len(), 1, "the cut removed the first version");
        assert!(!c.state().rows.contains_key(&(EntityType::Task, "t9".to_string())), "an empty set creates no row");
        assert!(Keys::of(&[Op::Hello, Op::Retire { device: dev(2) }, Op::Set { t: EntityType::Task, id: "t9".into(), v: BTreeMap::new() }]).is_empty());
    }
}
