//! The register catalogue of the to-do schema (`docs/spec.md` §5.2): the registers of every entity,
//! the text fields, the tag relations, and conflict marks (§7.7). The value types (heads with dots, text versions,
//! tombstones, relation and position keys) are the engine's.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

pub use stow_engine::register::{Head, Heads, LwwValue, TextOp, TextVersion, canonical_json, merge_max};

use super::Todo;
use super::hlc::Stamp;

pub type RelationKey = stow_engine::register::RelationKey<Todo>;
pub type PositionKey = stow_engine::register::PositionKey<Todo>;
pub type Tombstone = stow_engine::register::Tombstone<Todo>;

/// Entity kinds of `set` / `purge` ops (the `t` field). `section` is a row of `project_sections`; `device` is
/// the synced device list (§5.2, new in v2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EntityType {
    Task,
    Project,
    Section,
    Area,
    Tag,
    ChecklistItem,
    Device,
}

impl EntityType {
    pub const ALL: [EntityType; 7] = [
        EntityType::Task,
        EntityType::Project,
        EntityType::Section,
        EntityType::Area,
        EntityType::Tag,
        EntityType::ChecklistItem,
        EntityType::Device,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EntityType::Task => "task",
            EntityType::Project => "project",
            EntityType::Section => "section",
            EntityType::Area => "area",
            EntityType::Tag => "tag",
            EntityType::ChecklistItem => "checklist_item",
            EntityType::Device => "device",
        }
    }

    pub fn parse(s: &str) -> Option<EntityType> {
        EntityType::ALL.into_iter().find(|t| t.as_str() == s)
    }
}

/// How a register merges (§5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterKind {
    /// Causal heads; the greatest stamp wins among concurrent heads.
    Lww,
    /// Causal heads; the greater value (byte order) wins among concurrent heads; `updated_at`.
    Max,
    /// Written only at creation; merges like `Lww`.
    Once,
    /// Task title: a version graph; concurrent heads merge only when equal.
    Title,
    /// Notes of tasks, projects and areas: a version graph merged with diff3.
    Notes,
    /// The task's set of conflict marks: derived, nothing stored (§7.7).
    Marks,
}

impl RegisterKind {
    pub fn is_text(self) -> bool {
        matches!(self, RegisterKind::Title | RegisterKind::Notes)
    }
}

/// One register of an entity: its name in an op's `v`, its kind, and the row fields it holds. A register of
/// one field has that field's name; a group (`bucket`, `life`, `schedule`) holds several fields that are only
/// ever written together, so LWW keeps the invariants among them (BK1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisterSpec {
    pub name: &'static str,
    pub kind: RegisterKind,
    pub fields: &'static [&'static str],
}

const fn reg(name: &'static str, kind: RegisterKind, fields: &'static [&'static str]) -> RegisterSpec {
    RegisterSpec { name, kind, fields }
}

use RegisterKind::{Lww, Marks, Max, Notes, Once, Title};

const TASK: &[RegisterSpec] = &[
    reg("title", Title, &["title"]),
    reg("notes", Notes, &["notes"]),
    reg("bucket", Lww, &["is_inbox", "is_someday", "scheduled_at", "project_id"]),
    reg("section_id", Lww, &["section_id"]),
    reg("area_id", Lww, &["area_id"]),
    reg("due_at", Lww, &["due_at"]),
    // Reminders: a group, so a day and a time from two writers never mix.
    reg("reminder", Lww, &["reminder_day", "reminder_time"]),
    reg("life", Lww, &["status", "completed_at"]),
    reg("deleted_at", Lww, &["deleted_at"]),
    reg("created_at", Once, &["created_at"]),
    reg("updated_at", Max, &["updated_at"]),
    reg("split_from", Once, &["split_from"]),
    reg("conflicts", Marks, &["conflicts"]),
    // Repeats: the rule (the person's), how far the generators have made copies (every device's, never
    // lower), and a copy's template and key (written only by the generation that made it, RP7).
    reg("repeat", Lww, &["repeat"]),
    reg("repeat_through", Max, &["repeat_through"]),
    reg("repeat_of", Once, &["repeat_of"]),
];
const PROJECT: &[RegisterSpec] = &[
    reg("title", Lww, &["title"]),
    reg("notes", Notes, &["notes"]),
    reg("area_id", Lww, &["area_id"]),
    reg("schedule", Lww, &["scheduled_at", "is_someday"]),
    reg("due_at", Lww, &["due_at"]),
    reg("life", Lww, &["status", "completed_at"]),
    reg("position", Lww, &["position"]),
    reg("deleted_at", Lww, &["deleted_at"]),
    reg("created_at", Once, &["created_at"]),
    reg("updated_at", Max, &["updated_at"]),
];
const SECTION: &[RegisterSpec] = &[
    reg("project_id", Lww, &["project_id"]),
    reg("title", Lww, &["title"]),
    reg("position", Lww, &["position"]),
    reg("status", Lww, &["status"]),
    reg("deleted_at", Lww, &["deleted_at"]),
    reg("created_at", Once, &["created_at"]),
    reg("updated_at", Max, &["updated_at"]),
];
const AREA: &[RegisterSpec] = &[
    reg("title", Lww, &["title"]),
    reg("notes", Notes, &["notes"]),
    reg("position", Lww, &["position"]),
    reg("deleted_at", Lww, &["deleted_at"]),
    reg("created_at", Once, &["created_at"]),
    reg("updated_at", Max, &["updated_at"]),
];
const TAG: &[RegisterSpec] = &[
    reg("title", Lww, &["title"]),
    reg("color", Lww, &["color"]),
    reg("deleted_at", Lww, &["deleted_at"]),
    reg("created_at", Once, &["created_at"]),
    reg("updated_at", Max, &["updated_at"]),
];
const CHECKLIST_ITEM: &[RegisterSpec] = &[
    reg("task_id", Once, &["task_id"]),
    reg("title", Lww, &["title"]),
    reg("done", Lww, &["done"]),
    reg("position", Lww, &["position"]),
    reg("deleted_at", Lww, &["deleted_at"]),
    reg("created_at", Once, &["created_at"]),
    reg("updated_at", Max, &["updated_at"]),
    reg("repeat_of", Once, &["repeat_of"]),
];
const DEVICE: &[RegisterSpec] = &[reg("name", Lww, &["name"]), reg("created_at", Once, &["created_at"])];

/// The register catalogue of §5.2.
pub fn registers(t: EntityType) -> &'static [RegisterSpec] {
    match t {
        EntityType::Task => TASK,
        EntityType::Project => PROJECT,
        EntityType::Section => SECTION,
        EntityType::Area => AREA,
        EntityType::Tag => TAG,
        EntityType::ChecklistItem => CHECKLIST_ITEM,
        EntityType::Device => DEVICE,
    }
}

pub fn register(t: EntityType, name: &str) -> Option<&'static RegisterSpec> {
    registers(t).iter().find(|r| r.name == name)
}

/// The register that holds a row field (`id` is not a register: it is the row's key).
pub fn register_of_field(t: EntityType, field: &str) -> Option<&'static RegisterSpec> {
    registers(t).iter().find(|r| r.fields.contains(&field))
}

/// The value a register reads as when nothing wrote it (SY50). Instants default to the Unix epoch, which no
/// real write carries; a row only lacks its creation registers after a partial snapshot or a relation naming a
/// row not created yet.
pub fn default_value(t: EntityType, name: &str) -> Value {
    const EPOCH: &str = "1970-01-01T00:00:00.000Z";
    match (t, name) {
        (_, "title" | "notes" | "name") => json!(""),
        (EntityType::Task, "bucket") => json!({ "is_inbox": false, "is_someday": false, "scheduled_at": null, "project_id": null }),
        (EntityType::Task, "reminder") => json!({ "reminder_day": null, "reminder_time": null }),
        (EntityType::Project, "schedule") => json!({ "scheduled_at": null, "is_someday": false }),
        (_, "life") => json!({ "status": "open", "completed_at": null }),
        (EntityType::Section, "status") => json!("open"),
        (EntityType::ChecklistItem, "done") => json!(false),
        (EntityType::ChecklistItem, "task_id") => json!(""),
        (EntityType::Section, "project_id") => json!(""),
        (_, "created_at" | "updated_at") => json!(EPOCH),
        _ => Value::Null,
    }
}

/// A text field of a task (marks name which ones conflicted).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TextField {
    Title,
    Notes,
}

impl TextField {
    pub fn as_str(self) -> &'static str {
        match self {
            TextField::Title => "title",
            TextField::Notes => "notes",
        }
    }

    pub fn parse(s: &str) -> Option<TextField> {
        match s {
            "title" => Some(TextField::Title),
            "notes" => Some(TextField::Notes),
            _ => None,
        }
    }
}

/// One conflict mark of a task (§7.7): the mark id (the losing branch's root stamp), the partner task, the
/// fields that conflicted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictMark {
    pub id: Stamp,
    pub with: String,
    pub fields: BTreeSet<TextField>,
}

/// A task's marks as a two-phase set: a mark is present when it was added and its id was never cleared.
/// Union of both halves is the merge, so it is commutative, associative and idempotent, and a clear wins
/// over its mark in any arrival order. In v2 the add half is derived from the split (SP40) and only the
/// cleared half is stored (SP41).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MarkSet {
    added: BTreeMap<Stamp, ConflictMark>,
    cleared: BTreeSet<Stamp>,
}

impl MarkSet {
    pub fn add(&mut self, mark: ConflictMark) {
        // One mark id names one branch root; if two adds ever disagreed, the union keeps the union of the
        // fields with the smaller partner id, again order-independently.
        match self.added.get_mut(&mark.id) {
            None => {
                self.added.insert(mark.id, mark);
            }
            Some(existing) => {
                existing.fields.extend(mark.fields);
                if mark.with < existing.with {
                    existing.with = mark.with;
                }
            }
        }
    }

    pub fn clear(&mut self, id: Stamp) {
        self.cleared.insert(id);
    }

    pub fn merge(&mut self, other: &MarkSet) {
        for mark in other.added.values() {
            self.add(mark.clone());
        }
        self.cleared.extend(other.cleared.iter().copied());
    }

    /// The marks in effect, in mark-id order.
    pub fn active(&self) -> impl Iterator<Item = &ConflictMark> {
        self.added.values().filter(|m| !self.cleared.contains(&m.id))
    }

    pub fn is_cleared(&self, id: Stamp) -> bool {
        self.cleared.contains(&id)
    }
}

/// The three tag relations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Relation {
    TaskTags,
    ProjectTags,
    AreaTags,
}

impl Relation {
    pub const ALL: [Relation; 3] = [Relation::TaskTags, Relation::ProjectTags, Relation::AreaTags];

    pub fn as_str(self) -> &'static str {
        match self {
            Relation::TaskTags => "task_tags",
            Relation::ProjectTags => "project_tags",
            Relation::AreaTags => "area_tags",
        }
    }

    pub fn parse(s: &str) -> Option<Relation> {
        Relation::ALL.into_iter().find(|r| r.as_str() == s)
    }

    /// The entity type of the relation's owner.
    pub fn owner_type(self) -> EntityType {
        match self {
            Relation::TaskTags => EntityType::Task,
            Relation::ProjectTags => EntityType::Project,
            Relation::AreaTags => EntityType::Area,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::hlc::DeviceId;
    use super::super::change::Cid;
    use super::*;
    use serde_json::json;

    fn st(l: u64, c: u16, d: u64) -> Stamp {
        Stamp::new(l, c, DeviceId::new(d).unwrap_or(DeviceId::DERIVED)).unwrap()
    }

    fn cid(n: u8) -> Cid {
        Cid([n; 16])
    }

    #[test]
    fn the_catalogue_covers_every_row_field_once() {
        // Every row field of every entity.
        let fields: [(EntityType, &[&str]); 7] = [
            (
                EntityType::Task,
                &[
                    "title", "notes", "status", "is_inbox", "is_someday", "project_id", "section_id", "area_id", "scheduled_at", "due_at",
                    "reminder_day", "reminder_time", "created_at", "updated_at", "completed_at", "deleted_at", "split_from", "conflicts",
                    "repeat", "repeat_through", "repeat_of",
                ],
            ),
            (
                EntityType::Project,
                &["title", "notes", "area_id", "status", "position", "scheduled_at", "is_someday", "due_at", "created_at", "updated_at", "completed_at", "deleted_at"],
            ),
            (EntityType::Section, &["project_id", "title", "position", "status", "created_at", "updated_at", "deleted_at"]),
            (EntityType::Area, &["title", "notes", "position", "created_at", "updated_at", "deleted_at"]),
            (EntityType::Tag, &["title", "color", "created_at", "updated_at", "deleted_at"]),
            (EntityType::ChecklistItem, &["task_id", "title", "done", "position", "created_at", "updated_at", "deleted_at", "repeat_of"]),
            (EntityType::Device, &["name", "created_at"]),
        ];
        for (t, row_fields) in fields {
            let mut seen: Vec<&str> = registers(t).iter().flat_map(|r| r.fields.iter().copied()).collect();
            let total = seen.len();
            seen.sort();
            seen.dedup();
            assert_eq!(seen.len(), total, "{t:?}: a field is in two registers");
            let mut want: Vec<&str> = row_fields.to_vec();
            want.sort();
            assert_eq!(seen, want, "{t:?}");
            for f in row_fields {
                assert!(register_of_field(t, f).is_some());
            }
            let mut names: Vec<&str> = registers(t).iter().map(|r| r.name).collect();
            names.sort();
            names.dedup();
            assert_eq!(names.len(), registers(t).len(), "{t:?}: a register name twice");
        }
        assert_eq!(register_of_field(EntityType::Task, "scheduled_at").unwrap().name, "bucket");
        assert_eq!(register_of_field(EntityType::Project, "is_someday").unwrap().name, "schedule");
        assert_eq!(register_of_field(EntityType::Task, "reminder_time").unwrap().name, "reminder");
        assert_eq!(register(EntityType::Task, "reminder").unwrap().kind, RegisterKind::Lww);
        assert_eq!(default_value(EntityType::Task, "reminder"), json!({ "reminder_day": null, "reminder_time": null }));
        assert_eq!(register(EntityType::Task, "title").unwrap().kind, RegisterKind::Title);
        assert_eq!(register(EntityType::Project, "title").unwrap().kind, RegisterKind::Lww, "projects do not split (§5.2)");
        assert_eq!(register(EntityType::Area, "notes").unwrap().kind, RegisterKind::Notes);
        assert_eq!(register(EntityType::Device, "name").unwrap().kind, RegisterKind::Lww);
        // Repeats.
        assert_eq!(register(EntityType::Task, "repeat").unwrap().kind, RegisterKind::Lww);
        assert_eq!(register(EntityType::Task, "repeat_through").unwrap().kind, RegisterKind::Max);
        assert_eq!(register(EntityType::Task, "repeat_of").unwrap().kind, RegisterKind::Once);
        assert_eq!(register(EntityType::ChecklistItem, "repeat_of").unwrap().kind, RegisterKind::Once);
        for (t, name) in [(EntityType::Task, "repeat"), (EntityType::Task, "repeat_through"), (EntityType::Task, "repeat_of"), (EntityType::ChecklistItem, "repeat_of")] {
            assert_eq!(default_value(t, name), Value::Null, "{t:?} {name}");
        }
        assert_eq!(register_of_field(EntityType::Task, "id"), None);
        for t in EntityType::ALL {
            assert_eq!(EntityType::parse(t.as_str()), Some(t));
        }
    }

    #[test]
    fn lww_merge_is_commutative_associative_and_idempotent() {
        let values = [
            LwwValue { value: json!("a"), stamp: st(10, 0, 1) },
            LwwValue { value: json!("b"), stamp: st(10, 0, 2) },
            LwwValue { value: json!(null), stamp: st(11, 0, 1) },
            LwwValue { value: json!({ "x": 1, "y": 2 }), stamp: st(9, 5, 3) },
            // Same stamp, different value: never produced (SY25), still merged deterministically.
            LwwValue { value: json!("c"), stamp: st(10, 0, 2) },
        ];
        for a in &values {
            assert_eq!(&a.merge(a), a);
            for b in &values {
                assert_eq!(a.merge(b), b.merge(a), "{a:?} {b:?}");
                for c in &values {
                    assert_eq!(a.merge(b).merge(c), a.merge(&b.merge(c)));
                }
            }
        }
        assert_eq!(values[0].merge(&values[2]).value, json!(null), "later stamp wins");
        assert_eq!(values[1].merge(&values[4]).value, json!("c"));
    }

    #[test]
    fn canonical_json_sorts_keys_at_every_level() {
        let a = json!({ "b": [ { "z": 1, "a": 2 } ], "a": "x" });
        assert_eq!(canonical_json(&a), r#"{"a":"x","b":[{"a":2,"z":1}]}"#);
        assert_eq!(canonical_json(&json!("é\n")), r#""é\n""#);
        assert_eq!(canonical_json(&json!("\u{1}\t\"\\")), r#""\u0001\t\"\\""#);
    }

    #[test]
    fn max_register() {
        assert_eq!(merge_max("2026-11-15T10:00:00.000Z", "2026-11-15T09:00:00.000Z"), "2026-11-15T10:00:00.000Z");
        assert_eq!(merge_max("2026-11-15T09:00:00.000Z", "2026-11-15T10:00:00.000Z"), "2026-11-15T10:00:00.000Z");
    }

    #[test]
    fn heads_keep_concurrent_writes_and_drop_the_causal_past() {
        let h = |v: &str, s: Stamp, d: u8| Head { value: json!(v), stamp: s, dot: cid(d) };
        // w1 and w2 concurrent; w3 saw w1 only; w4 saw both.
        let (w1, w2, w3, w4) = (h("a", st(10, 0, 1), 1), h("b", st(20, 0, 2), 2), h("c", st(5, 0, 3), 3), h("d", st(6, 0, 4), 4));
        let past = |w: u8| -> Vec<u8> {
            match w {
                3 => vec![1, 3],
                4 => vec![1, 2, 3, 4],
                x => vec![x],
            }
        };
        let orders: [[usize; 3]; 2] = [[0, 1, 2], [1, 0, 2]];
        let writes = [w1.clone(), w2.clone(), w3.clone()];
        let mut results = Vec::new();
        for order in orders {
            let mut r = Heads::default();
            for i in order {
                let w = writes[i].clone();
                let p = past(w.dot.0[0]);
                r.apply(w, |d| p.contains(&d.0[0]));
            }
            results.push(r);
        }
        assert_eq!(results[0], results[1], "concurrent writes commute");
        let r = &results[0];
        assert_eq!(r.len(), 2, "w3 replaced w1, w2 stays");
        // w3's stamp (5) is smaller than w1's (10): causal, not stamp order, decides (§5.1).
        assert_eq!(r.resolve_lww().unwrap().value, json!("b"), "the greatest concurrent head wins");
        let mut r2 = r.clone();
        let p = past(4);
        r2.apply(w4, |d| p.contains(&d.0[0]));
        assert_eq!(r2.len(), 1);
        assert_eq!(r2.resolve_lww().unwrap().value, json!("d"), "a write that saw everything replaces everything, whatever its stamp");
        assert_eq!(Heads::from_json(&r.to_json()).unwrap(), *r);
    }

    #[test]
    fn heads_join_is_the_dotfun_join() {
        let h = |v: &str, d: u8| Head { value: json!(v), stamp: st(u64::from(d), 0, 1), dot: cid(d) };
        // A delivered {1, 2} with heads {2} (2 replaced 1); B delivered {1, 3} with heads {1, 3} (concurrent).
        let mut a = Heads::default();
        a.insert(h("two", 2));
        let mut b = Heads::default();
        b.insert(h("one", 1));
        b.insert(h("three", 3));
        let cov_a = |d: &Cid| [1, 2].contains(&d.0[0]);
        let cov_b = |d: &Cid| [1, 3].contains(&d.0[0]);
        let ab = a.join(&b, cov_a, cov_b);
        let ba = b.join(&a, cov_b, cov_a);
        assert_eq!(ab, ba);
        let values: Vec<Value> = ab.iter().map(|x| x.value.clone()).collect();
        assert_eq!(values, [json!("two"), json!("three")], "1 was seen and replaced by A; 2 and 3 are concurrent");
        assert_eq!(ab.join(&ab, |_| true, |_| true), ab, "idempotent");
    }

    #[test]
    fn max_heads_resolve_by_value() {
        let mut r = Heads::default();
        r.insert(Head { value: json!("2026-11-15T10:00:00.000Z"), stamp: st(1, 0, 1), dot: cid(1) });
        r.insert(Head { value: json!("2026-11-15T09:00:00.000Z"), stamp: st(9, 0, 1), dot: cid(2) });
        assert_eq!(r.resolve_max().unwrap().value, json!("2026-11-15T10:00:00.000Z"));
        assert_eq!(r.resolve_lww().unwrap().value, json!("2026-11-15T09:00:00.000Z"));
        assert!(Heads::default().resolve_lww().is_none());
        // Rules 5: a null head is the least value; alone, it is the reading.
        let mut n = Heads::default();
        n.insert(Head { value: json!(null), stamp: st(9, 0, 1), dot: cid(3) });
        assert_eq!(n.resolve_max().unwrap().value, json!(null));
        n.insert(Head { value: json!("2026-12-07"), stamp: st(1, 0, 1), dot: cid(4) });
        assert_eq!(n.resolve_max().unwrap().value, json!("2026-12-07"), "a date beats a concurrent null");
    }

    #[test]
    fn text_values_round_trip() {
        let op = TextOp::from_json(&json!({ "text": "x", "base": ["000000000001-0000-0000000000000001"] })).unwrap();
        assert_eq!(op.base.len(), 1);
        assert_eq!(TextOp::from_json(&op.to_json()).unwrap(), op);
        assert!(TextOp::from_json(&json!({ "text": "x", "base": ["nope"] })).is_none());
        assert!(TextOp::from_json(&json!({ "text": "x", "base": [], "base_text": "" })).is_none(), "v1's base_text is gone");
        let v = TextVersion { stamp: st(5, 0, 1), text: "t".into(), parents: [st(4, 0, 1)].into(), dot: cid(7) };
        assert_eq!(TextVersion::from_json(&v.to_json()).unwrap(), v);
    }

    #[test]
    fn effective_purge_is_the_greatest_stamp() {
        let p = |l: u64, succ: Option<&str>| Tombstone {
            t: EntityType::Task,
            id: "t".into(),
            stamp: st(l, 0, 1),
            dot: cid(l as u8),
            successor: succ.map(|s| (EntityType::Project, s.to_string())),
        };
        let a = p(10, Some("p1"));
        let b = p(20, Some("p2"));
        assert_eq!(Tombstone::effective([&a, &b]).unwrap().successor.as_ref().unwrap().1, "p2");
        assert_eq!(Tombstone::effective([&b, &a]).unwrap().successor.as_ref().unwrap().1, "p2");
        // Equal stamps: the greater successor JSON.
        let mut c = p(20, Some("p3"));
        c.dot = cid(99);
        assert_eq!(Tombstone::effective([&b, &c]).unwrap().successor.as_ref().unwrap().1, "p3");
        assert_eq!(Tombstone::effective([&c, &b]).unwrap().successor.as_ref().unwrap().1, "p3");
    }

    #[test]
    fn mark_set_is_a_two_phase_set() {
        let mark = |id: Stamp, with: &str, field: TextField| ConflictMark { id, with: with.into(), fields: [field].into() };
        let (m1, m2) = (st(10, 1, 0), st(12, 1, 0));
        let mut x = MarkSet::default();
        x.add(mark(m1, "k1", TextField::Title));
        let mut y = MarkSet::default();
        y.clear(m1); // a clear can arrive before its mark
        y.add(mark(m2, "k2", TextField::Notes));
        let mut xy = x.clone();
        xy.merge(&y);
        let mut yx = y.clone();
        yx.merge(&x);
        assert_eq!(xy, yx);
        assert_eq!(xy.active().map(|m| m.id).collect::<Vec<_>>(), [m2]);
        let mut again = xy.clone();
        again.merge(&xy);
        assert_eq!(again, xy, "idempotent");
        assert!(xy.is_cleared(m1));
        let mut a = MarkSet::default();
        a.add(mark(m1, "k", TextField::Title));
        let mut b = MarkSet::default();
        b.add(mark(m1, "k", TextField::Notes));
        let mut ab = a.clone();
        ab.merge(&b);
        let mut ba = b.clone();
        ba.merge(&a);
        assert_eq!(ab, ba);
        assert_eq!(ab.active().next().unwrap().fields.len(), 2);
    }

    #[test]
    fn names_parse_back() {
        for r in Relation::ALL {
            assert_eq!(Relation::parse(r.as_str()), Some(r));
        }
        for f in [TextField::Title, TextField::Notes] {
            assert_eq!(TextField::parse(f.as_str()), Some(f));
        }
        assert_eq!(Relation::parse("tags"), None);
    }
}
