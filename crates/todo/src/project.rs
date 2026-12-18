//! The projection (`docs/spec.md` §7): the pure read-time function from the merged state to what
//! queries return. Order (§7 preamble): tombstones and successors (§7.8, §7.10), text assignment and splits
//! with copies and their overlay (§7.3-§7.6), marks (§7.7), repairs (§7.9), rollover (§7.11), ordering (§8,
//! SP25). Nothing here writes; a projection depends only on the state (and the device's `local_day`), so it
//! cannot depend on arrival order (SP7).
//!
//! Choices this file makes where the spec leaves room (each is listed in the sync-conformance README):
//! - TX1 lineage: the entity, its `split_from` chain, then its conversion predecessors (each with its own
//!   lineage): every id whose purge named this entity as successor, not only those whose effective successor
//!   (SY63) it is. The chain follows written `split_from`s, and through a row-less copy the original it was
//!   derived from (`project`). A parent stamp found nowhere in the lineage is dropped (treated as absent).
//! - TX1 shared stamps (rules 4): a parent stamp also names the versions with it on later entities of the lineage
//!   that are in `assigned(context, f)` (the writing task, or the first task of a project's lineage); `project`
//!   repeats with the parents a round adds (`shared_stamp_parents`) until none is added.
//! - SP25: a task inherits a list position only where it has no position register of its own (a null is its
//!   own: the task was taken out of that list).
//! - SP22-SP24: an unwritten copy inherits the original's checklist items and tag relations; once the copy has
//!   a row of its own (materialized, SP26) it has only its own items and relations. Plain registers inherit
//!   per register in both cases, as SP22 says.
//! - SY71: a version assigned to a converted task (its own, or a branch handed to it as a copy, SP21) is
//!   retargeted when it is not in the causal past of the *effective* purge (SY63), since retargeting goes to
//!   the effective successor only.
//! - §7.6: the divider text puts the winner group first, then each losing branch in rank order; a branch whose
//!   heads conflict among themselves is laid out the same way, recursively.
//! - SP25: list entries sort by `(key, entity type, split path)`; the store's list-specific comparators
//!   (OR2-OR4, LS6, LS8, SE5) are the application's, applied on top.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::causal::Past;
use super::change::Cid;
use super::derived_id::{split_copy_id, split_item_id};
use super::hlc::{DeviceId, Stamp};
use super::register::{
    EntityType, Head, Heads, PositionKey, RegisterKind, Relation, RelationKey, TextField, Tombstone, default_value, registers,
};
use super::state::{EntityKey, Row, State};
use super::text::{Graph, Merger, Node, NodeSet};

/// The text placed between the two sides of an unmergeable project or area note (§7.6).
pub const DIVIDER: &str = "\n\n- - -\n\n";

/// A text version's identity: field, the entity it was written on, stamp and dot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VersionRef {
    pub field: TextField,
    pub owner: EntityKey,
    pub stamp: Stamp,
    pub dot: Cid,
}

/// One derived copy (SP20): the task it split from, the losing branch's root, and the fields that split.
#[derive(Debug, Clone, PartialEq)]
pub struct CopyInfo {
    pub original: String,
    pub root: Stamp,
    pub fields: BTreeSet<TextField>,
    /// The losing heads handed to the copy, per field.
    pub branch_heads: BTreeSet<VersionRef>,
    /// Every version of the losing branches handed to the copy (SP5's `B`), per field: an editor whose base lies
    /// here continues in the copy.
    pub branch_versions: BTreeSet<VersionRef>,
    /// The copy has a row of its own (SP26).
    pub materialized: bool,
    pub visible: bool,
}

/// What the queries read. Rows are JSON objects keyed by field name.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Projection {
    pub tasks: BTreeMap<String, Map<String, Value>>,
    pub projects: BTreeMap<String, Map<String, Value>>,
    pub sections: BTreeMap<String, Map<String, Value>>,
    pub areas: BTreeMap<String, Map<String, Value>>,
    pub tags: BTreeMap<String, Map<String, Value>>,
    pub checklist_items: BTreeMap<String, Map<String, Value>>,
    pub devices: BTreeMap<String, Map<String, Value>>,
    /// Attached relations with their value (`{position}`).
    pub relations: BTreeMap<RelationKey, Value>,
    /// Per list: `(entity type, id, key, inherited from split_from)` in `(key, type, split path)` order.
    pub positions: BTreeMap<String, Vec<(EntityType, String, String, bool)>>,
    pub members: BTreeSet<DeviceId>,
    pub copies: BTreeMap<String, CopyInfo>,
    /// The displayed versions of every visible task, project and area (TX7).
    pub displayed: BTreeSet<VersionRef>,
    /// The same, per entity that displays them.
    pub displayed_on: BTreeMap<EntityKey, BTreeSet<VersionRef>>,
    /// `anc*` of `displayed`: every version whose text flowed into something visible.
    pub coverage: BTreeSet<VersionRef>,
    /// `anc*` of what hidden tasks would display: tasks that are purged, and unwritten copies of purged tasks
    /// (text that is gone because of a purge, SY62 / SP28), and the titles of converted tasks (the project's
    /// title is LWW). A converted task's notes are not here: they continue in the successor (SY70, SY71).
    /// Also the notes of purged projects and areas.
    pub hidden_coverage: BTreeSet<VersionRef>,
    pub split_paths: BTreeMap<String, Vec<String>>,
    /// Every derived checklist item id the projection considered (SP23) and the copy it belongs to, shown or not
    /// (a purged one included): what a store that projects part of the state needs to find the copy from the item.
    pub derived_items: BTreeMap<String, String>,
    /// SP30's read set: `split_copy_id(task, stamp)` for every stamp among the versions assigned to a task (its own
    /// and a branch handed to it) and that task, whenever the task has the two versions a copy needs. The
    /// projection of the task reads the tombstones of exactly these ids, purged now or not, so a purge of one of
    /// them changes what the task shows.
    pub copy_probes: BTreeMap<String, String>,
}

fn resolve(kind: RegisterKind, h: &Heads) -> Option<Value> {
    match kind {
        RegisterKind::Max => h.resolve_max().map(|x| x.value.clone()),
        _ => h.resolve_lww().map(|x| x.value.clone()),
    }
}

/// RP7 (repeats, rules 5): the generating dots of a row, the dots of the heads of its `repeat_of` register.
/// Empty for every row that is not a copy, so every rules-4 state projects as before.
fn generating_dots(s: &State, key: &EntityKey) -> BTreeSet<Cid> {
    s.rows.get(key).and_then(|r| r.regs.get("repeat_of")).map(|h| h.iter().map(|x| x.dot).collect()).unwrap_or_default()
}

/// `resolve` after RP7: a generating head is dropped when a head that is not generating is there.
fn resolve_weak(kind: RegisterKind, h: &Heads, gdots: &BTreeSet<Cid>) -> Option<Value> {
    match h.weakened(gdots) {
        Some(w) => resolve(kind, &w),
        None => resolve(kind, h),
    }
}

/// `resolve_lww` after RP7, for relations and positions owned by a row.
fn lww_weak(h: &Heads, gdots: &BTreeSet<Cid>) -> Option<Head> {
    match h.weakened(gdots) {
        Some(w) => w.resolve_lww().cloned(),
        None => h.resolve_lww().cloned(),
    }
}

/// One field's version graph over every row of the state.
struct FieldGraph {
    field: TextField,
    graph: Graph,
    refs: Vec<VersionRef>,
    by_owner: BTreeMap<EntityKey, Vec<usize>>,
    /// TX1 (rules 4): parent stamps that more than one entity of the writer's lineage holds. Per version: the task
    /// whose displayed versions the writer named (`context`) and the versions with that stamp past the first
    /// entity holding it. Each is a parent too when it is in `assigned(context, f)` (`shared_stamp_parents`).
    ambiguous: Vec<(usize, String, Vec<usize>)>,
}

struct TaskCalc {
    parent: Option<String>,
    derived: bool,
    regs: BTreeMap<&'static str, Value>,
    x: Map<String, Value>,
    /// Per field (title, notes): shown text and displayed nodes.
    text: [(String, Vec<usize>); 2],
    /// Per field: `assigned(E, f)` (own versions plus a handed branch), for SY71.
    assigned: [NodeSet; 2],
    copies: BTreeMap<String, PendingCopy>,
}

#[derive(Default)]
struct PendingCopy {
    root: Option<Stamp>,
    fields: BTreeSet<TextField>,
    handed: [Option<NodeSet>; 2],
    heads: BTreeSet<VersionRef>,
    versions: BTreeSet<VersionRef>,
}

struct Ctx<'a> {
    s: &'a State,
    ix: &'a dyn Past,
    eff: BTreeMap<EntityKey, &'a Tombstone>,
    fg: [&'a FieldGraph; 2],
    mergers: [&'a Merger<'a>; 2],
    calcs: BTreeMap<String, TaskCalc>,
    order: Vec<String>,
    /// Per field: versions superseded by the purge of a copy (SP30); hidden coverage.
    superseded: [Vec<usize>; 2],
    /// `Projection::copy_probes`, collected where SP30 looks the copies up.
    probes: BTreeMap<String, String>,
}

const FIELDS: [TextField; 2] = [TextField::Title, TextField::Notes];

fn written_split_from(s: &State, id: &str) -> Option<String> {
    s.rows
        .get(&(EntityType::Task, id.to_string()))
        .and_then(|r| r.regs.get("split_from"))
        .and_then(|h| h.resolve_lww())
        .and_then(|h| h.value.as_str().map(str::to_string))
}

fn build_graph(s: &State, field: TextField, lineage: &dyn Fn(&EntityKey) -> Vec<EntityKey>, extra: &BTreeSet<(usize, usize)>) -> FieldGraph {
    let name = field.as_str();
    let mut refs = Vec::new();
    let mut entries = Vec::new();
    let mut by_owner: BTreeMap<EntityKey, Vec<usize>> = BTreeMap::new();
    let mut by_stamp: BTreeMap<EntityKey, BTreeMap<Stamp, Vec<usize>>> = BTreeMap::new();
    for (key, row) in &s.rows {
        // Only tasks have titles as text; notes are tasks, projects and areas.
        if field == TextField::Title && key.0 != EntityType::Task {
            continue;
        }
        let Some(vs) = row.text.get(name) else { continue };
        for v in vs {
            let i = refs.len();
            refs.push(VersionRef { field, owner: key.clone(), stamp: v.stamp, dot: v.dot });
            entries.push(v);
            by_owner.entry(key.clone()).or_default().push(i);
            by_stamp.entry(key.clone()).or_default().entry(v.stamp).or_default().push(i);
        }
    }
    let mut lineages: BTreeMap<EntityKey, Vec<EntityKey>> = BTreeMap::new();
    let mut nodes = Vec::with_capacity(entries.len());
    let mut ambiguous = Vec::new();
    for (i, v) in entries.iter().enumerate() {
        let owner = &refs[i].owner;
        let lin = lineages.entry(owner.clone()).or_insert_with(|| lineage(owner));
        let mut parents = Vec::new();
        for p in &v.parents {
            let Some(first) = lin.iter().position(|o| by_stamp.get(o).is_some_and(|m| m.contains_key(p))) else { continue };
            parents.extend(by_stamp[&lin[first]][p].iter().copied());
            // One change can write one field on two entities of a lineage: a copy materialized together with an
            // edit of its original (SP26). Later, the original's version may be handed to the copy (SP21), so the
            // copy displayed both under one stamp.
            let later: Vec<usize> = lin[first + 1..].iter().filter_map(|o| by_stamp.get(o).and_then(|m| m.get(p))).flatten().copied().collect();
            if !later.is_empty()
                && let Some(context) = lin.iter().find(|k| k.0 == EntityType::Task)
            {
                ambiguous.push((i, context.1.clone(), later));
            }
        }
        parents.extend(extra.range((i, 0)..(i + 1, 0)).map(|&(_, u)| u));
        parents.sort_unstable();
        parents.dedup();
        nodes.push(Node { stamp: v.stamp, text: v.text.clone(), parents });
    }
    FieldGraph { field, graph: Graph::new(nodes), refs, by_owner, ambiguous }
}

/// TX1 (rules 4): the parent links a shared stamp adds, given the assignments of a projection. A version that names a
/// stamp held by several entities of its lineage names, besides the first entity's versions, every version with that
/// stamp that its context task displayed: those in `assigned(context, f)`, a branch handed to it (SP21). Without
/// this, the original's version stays outside the ancestry of what was written on top of it, so it reappears as a
/// head of the copy, or, after a conversion, its text is in the project but not in the project's history (P8).
fn shared_stamp_parents(cx: &Ctx, extra: &[BTreeSet<(usize, usize)>; 2]) -> [BTreeSet<(usize, usize)>; 2] {
    let mut out: [BTreeSet<(usize, usize)>; 2] = [BTreeSet::new(), BTreeSet::new()];
    for fi in 0..2 {
        for (child, context, later) in &cx.fg[fi].ambiguous {
            let Some(calc) = cx.calcs.get(context) else { continue };
            for &u in later {
                if calc.assigned[fi].contains(u) && !extra[fi].contains(&(*child, u)) {
                    out[fi].insert((*child, u));
                }
            }
        }
    }
    out
}

/// The task a task id continues in TX1's lineage and SP25's split path: its written `split_from` when it has a
/// row, otherwise the original it was derived from (`links`), if known.
fn lineage_parent(s: &State, links: &BTreeMap<String, String>, id: &str) -> Option<String> {
    if s.rows.contains_key(&(EntityType::Task, id.to_string())) { written_split_from(s, id) } else { links.get(id).cloned() }
}

/// Row-less task ids that some written `split_from` chain reaches and whose original is not in `links` yet.
fn unlinked(s: &State, links: &BTreeMap<String, String>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for key in s.rows.keys().filter(|k| k.0 == EntityType::Task) {
        let mut seen = BTreeSet::from([key.1.clone()]);
        let mut cur = key.1.clone();
        while let Some(p) = lineage_parent(s, links, &cur) {
            if !seen.insert(p.clone()) {
                break;
            }
            if !s.rows.contains_key(&(EntityType::Task, p.clone())) && !links.contains_key(&p) {
                out.insert(p);
                break;
            }
            cur = p;
        }
    }
    out
}

/// The projection of a state. `local_day` is the device's `local_day` (SY75); `None` = no rollover.
///
/// A materialized copy of a copy that was never written (SP26 writes only the copy being edited) names in its
/// `split_from` a task with no row, so neither TX1's lineage nor the processing order can follow the written
/// chain to the original. The original of such an id is a fact of the id itself (`split_copy_id(original,
/// root)`), found when the projection derives that copy. So the projection is repeated with every such link
/// learned, until no chain reaches an unlinked row-less id. Links are only added, so this ends after at most as
/// many rounds as there are such ids; in the common case (no such chain) it runs once.
pub fn project(s: &State, ix: &dyn Past, local_day: Option<&str>) -> Projection {
    let mut links: BTreeMap<String, String> = BTreeMap::new();
    let mut extra: [BTreeSet<(usize, usize)>; 2] = [BTreeSet::new(), BTreeSet::new()];
    loop {
        let (p, more) = project_with(s, ix, local_day, &links, &extra);
        let mut added = false;
        for id in unlinked(s, &links) {
            if let Some(c) = p.copies.get(&id) {
                links.insert(id, c.original.clone());
                added = true;
            }
        }
        for (fi, m) in more.into_iter().enumerate() {
            added |= !m.is_empty();
            extra[fi].extend(m);
        }
        if !added {
            return p;
        }
    }
}

/// One round of the projection with the links and shared-stamp parents learned so far, and the shared-stamp parents
/// (TX1, rules 4) this round's assignments add. Both only grow, so `project` ends.
fn project_with(
    s: &State,
    ix: &dyn Past,
    local_day: Option<&str>,
    links: &BTreeMap<String, String>,
    extra: &[BTreeSet<(usize, usize)>; 2],
) -> (Projection, [BTreeSet<(usize, usize)>; 2]) {
    // §7.8, SY63: effective purges and successors.
    let eff: BTreeMap<EntityKey, &Tombstone> =
        s.tombstones.iter().filter_map(|(k, ts)| Tombstone::effective(ts.iter()).map(|t| (k.clone(), t))).collect();
    // Retargeting (SY71) goes to the effective successor only; the lineage of TX1 links every successor a purge
    // named to its predecessor, since that successor's own first version is based on the predecessor's.
    let mut preds: BTreeMap<EntityKey, Vec<EntityKey>> = BTreeMap::new();
    let mut lineage_preds: BTreeMap<EntityKey, Vec<EntityKey>> = BTreeMap::new();
    for (k, t) in &eff {
        if let Some((st, sid)) = &t.successor {
            preds.entry((*st, sid.clone())).or_default().push(k.clone());
        }
    }
    for (k, ts) in &s.tombstones {
        for t in ts {
            if let Some((st, sid)) = &t.successor {
                let e = lineage_preds.entry((*st, sid.clone())).or_default();
                if !e.contains(k) {
                    e.push(k.clone());
                }
            }
        }
    }
    let lineage = |k: &EntityKey| -> Vec<EntityKey> {
        fn walk(
            s: &State,
            links: &BTreeMap<String, String>,
            preds: &BTreeMap<EntityKey, Vec<EntityKey>>,
            k: &EntityKey,
            out: &mut Vec<EntityKey>,
        ) {
            let mut chain = vec![k.clone()];
            let mut cur = k.clone();
            while cur.0 == EntityType::Task {
                match lineage_parent(s, links, &cur.1) {
                    Some(sf) if !chain.contains(&(EntityType::Task, sf.clone())) && !out.contains(&(EntityType::Task, sf.clone())) => {
                        cur = (EntityType::Task, sf);
                        chain.push(cur.clone());
                    }
                    _ => break,
                }
            }
            for c in chain {
                if !out.contains(&c) {
                    out.push(c);
                }
            }
            for p in preds.get(k).into_iter().flatten() {
                if !out.contains(p) {
                    walk(s, links, preds, p, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(s, links, &lineage_preds, k, &mut out);
        out
    };
    let title = build_graph(s, TextField::Title, &lineage, &extra[0]);
    let notes = build_graph(s, TextField::Notes, &lineage, &extra[1]);
    let mt = Merger::new(&title.graph, TextField::Title);
    let mn = Merger::new(&notes.graph, TextField::Notes);
    let mut cx = Ctx { s, ix, eff, fg: [&title, &notes], mergers: [&mt, &mn], calcs: BTreeMap::new(), order: Vec::new(), superseded: [Vec::new(), Vec::new()], probes: BTreeMap::new() };

    // §7.4-§7.5: tasks, originals before their copies. A task whose `split_from` chain reaches a row-less id
    // (a copy of a copy that was never written) waits until every other task ran, so that the copy it continues
    // has been derived and hands it its branch (SP21) instead of the task being taken for an original.
    let task_ids: Vec<String> = s.rows.keys().filter(|k| k.0 == EntityType::Task).map(|k| k.1.clone()).collect();
    let mut rank: BTreeMap<String, (bool, usize)> = BTreeMap::new();
    for id in &task_ids {
        let mut d = 0;
        let mut dangling = false;
        let mut seen = BTreeSet::from([id.clone()]);
        let mut cur = id.clone();
        while let Some(sf) = written_split_from(s, &cur) {
            if !seen.insert(sf.clone()) {
                break;
            }
            if !s.rows.contains_key(&(EntityType::Task, sf.clone())) {
                dangling = true;
                break;
            }
            d += 1;
            cur = sf;
        }
        rank.insert(id.clone(), (dangling, d));
    }
    let mut sorted = task_ids.clone();
    sorted.sort_by(|a, b| rank[a].cmp(&rank[b]).then_with(|| a.cmp(b)));
    for id in &sorted {
        process_task(&mut cx, id, None);
    }
    let more = shared_stamp_parents(&cx, extra);
    (finish(cx, &preds, local_day), more)
}

fn process_task(cx: &mut Ctx, id: &str, parent: Option<(String, [Option<NodeSet>; 2])>) {
    if cx.calcs.contains_key(id) {
        return;
    }
    let key = (EntityType::Task, id.to_string());
    let row = cx.s.rows.get(&key);
    let derived = parent.is_some();
    let (parent_id, handed) = match parent {
        Some((p, h)) => (Some(p), h),
        None => (written_split_from(cx.s, id).filter(|p| cx.calcs.contains_key(p)), [None, None]),
    };
    let mut text: [(String, Vec<usize>); 2] = [(String::new(), Vec::new()), (String::new(), Vec::new())];
    let mut copies: BTreeMap<String, PendingCopy> = BTreeMap::new();
    let mut assigned_sets: [NodeSet; 2] = [NodeSet::default(), NodeSet::default()];
    let gdots = generating_dots(cx.s, &key);
    for fi in 0..2 {
        let fg = cx.fg[fi];
        let own: Vec<usize> = fg.by_owner.get(&key).cloned().unwrap_or_default();
        let mut assigned = NodeSet::from_iter(own.iter().copied());
        if let Some(h) = &handed[fi] {
            assigned.union_with(h);
        }
        // SP30: the branch a purged copy held, and what only extends it, is gone with the copy.
        let (gone, probes) = superseded_by_purged_copies(cx, id, fi, &assigned);
        cx.probes.extend(probes.into_iter().map(|c| (c, id.to_string())));
        if !gone.is_empty() {
            let live = assigned.minus(&gone);
            if !live.is_empty() {
                cx.superseded[fi].extend(gone.iter());
                assigned = live;
            }
        }
        assigned_sets[fi] = assigned.clone();
        if own.is_empty() && handed[fi].is_none() {
            if let Some(p) = &parent_id {
                text[fi] = cx.calcs[p].text[fi].clone();
            }
            continue;
        }
        let mut heads = fg.graph.heads(assigned.iter());
        // RP7: generating versions lose to the others; when every head is generating, the greatest stamp shows and
        // nothing splits. What is dropped is hidden coverage, as a superseded branch is.
        if !gdots.is_empty() && heads.len() > 1 {
            let (weak, strong): (Vec<usize>, Vec<usize>) = heads.iter().partition(|&&h| gdots.contains(&fg.refs[h].dot));
            if !weak.is_empty() {
                let keep = if strong.is_empty() {
                    vec![*weak.iter().max_by_key(|&&h| fg.graph.node(h).stamp).expect("not empty")]
                } else {
                    strong
                };
                cx.superseded[fi].extend(heads.iter().copied().filter(|h| !keep.contains(h)));
                heads = keep;
            }
        }
        if heads.len() == 1 {
            text[fi] = (fg.graph.node(heads[0]).text.clone(), heads);
            continue;
        }
        let part = cx.mergers[fi].partition(&heads);
        text[fi] = (part.shown.clone(), part.winners.clone());
        for b in part.branches {
            let root = fg.graph.node(b.root).stamp;
            let cid = split_copy_id(id, root);
            let pc = copies.entry(cid).or_default();
            pc.root = Some(pc.root.map_or(root, |r| r.min(root)));
            pc.fields.insert(FIELDS[fi]);
            pc.heads.extend(b.heads.iter().map(|&h| fg.refs[h].clone()));
            pc.versions.extend(b.versions.iter().map(|v| fg.refs[v].clone()));
            // Two branches of one field share a copy only when their roots share a stamp (a fork, SY42): the copy
            // gets both.
            match &mut pc.handed[fi] {
                Some(h) => h.union_with(&b.versions),
                slot => *slot = Some(b.versions),
            }
        }
    }
    // Plain registers, with the copy overlay of SP22.
    let parent_calc = parent_id.as_ref().and_then(|p| cx.calcs.get(p));
    let mut regs: BTreeMap<&'static str, Value> = BTreeMap::new();
    for spec in registers(EntityType::Task) {
        if spec.kind.is_text() || spec.kind == RegisterKind::Marks {
            continue;
        }
        let own = row.and_then(|r| r.regs.get(spec.name)).and_then(|h| resolve_weak(spec.kind, h, &gdots));
        let inherited = parent_calc.and_then(|p| p.regs.get(spec.name).cloned());
        let v = match spec.name {
            "split_from" if derived => parent_id.clone().map(Value::String),
            "updated_at" => match (own, inherited) {
                (Some(a), Some(b)) => Some(if b.as_str().unwrap_or("") > a.as_str().unwrap_or("") { b } else { a }),
                (a, b) => a.or(b),
            },
            "split_from" => own.or_else(|| parent_id.clone().map(Value::String)),
            _ => own.or(inherited),
        };
        regs.insert(spec.name, v.unwrap_or_else(|| default_value(EntityType::Task, spec.name)));
    }
    let x = row.map(|r| resolve_x(r, &gdots)).unwrap_or_default();
    cx.calcs.insert(id.to_string(), TaskCalc { parent: parent_id, derived, regs, x, text, assigned: assigned_sets, copies: BTreeMap::new() });
    cx.order.push(id.to_string());
    let child_ids: Vec<String> = copies.keys().cloned().collect();
    let handed_copies: Vec<(String, [Option<NodeSet>; 2])> = copies.iter_mut().map(|(k, pc)| (k.clone(), std::mem::take(&mut pc.handed))).collect();
    cx.calcs.get_mut(id).expect("just inserted").copies = copies;
    for (cid, handed) in handed_copies {
        process_task(cx, &cid, Some((id.to_string(), handed)));
    }
    debug_assert!(child_ids.iter().all(|c| cx.calcs.contains_key(c)));
}

/// SP30 (rules 2): the versions of `assigned(id, f)` that the purge of a copy of `id` superseded. For each version
/// `r` whose stamp names a purged copy `K = split_copy_id(id, stamp(r))` whose effective purge `P` (SY63) names no
/// successor (a converted copy's text continues in its project, SY71): the partition of
/// `heads(assigned ∩ past(P))` (what the purging device showed) gives the branch `B` rooted at `stamp(r)` and the
/// winner group `G`; the winner side is `W = anc*(G) \ anc*(B)`. A version is superseded when its ancestry meets `B`
/// and not `W`: the branch itself, and later versions that only continue it (a device that never saw the split or
/// the purge typing on the copy's side, SP21). A version that also builds on the winner side (an edit made where the
/// two sides showed merged) is an edit of the original and stays. The result is a function of the set: `past(P)` is
/// fixed, so later arrivals never revive the branch (§7.15 case 6).
///
/// Also returns the copy ids whose tombstones this looks up, purged or not (`Projection::copy_probes`).
fn superseded_by_purged_copies(cx: &Ctx, id: &str, fi: usize, assigned: &NodeSet) -> (NodeSet, Vec<String>) {
    let mut gone = NodeSet::default();
    let mut probes = Vec::new();
    let fg = cx.fg[fi];
    let nodes: Vec<usize> = assigned.iter().collect();
    // A copy needs two heads, so a single version can root none.
    if nodes.len() < 2 {
        return (gone, probes);
    }
    let mut stamps: BTreeSet<Stamp> = BTreeSet::new();
    for &r in &nodes {
        let stamp = fg.graph.node(r).stamp;
        if !stamps.insert(stamp) {
            continue;
        }
        let copy = split_copy_id(id, stamp);
        // A conversion of the copy is no loss: its branch continues in the successor (SY70, SY71).
        let purge = cx.eff.get(&(EntityType::Task, copy.clone())).filter(|t| t.successor.is_none());
        probes.push(copy);
        let Some(t) = purge else { continue };
        let before: Vec<usize> = nodes.iter().copied().filter(|&v| cx.ix.in_past(&fg.refs[v].dot, &t.dot)).collect();
        let heads = fg.graph.heads(before.iter().copied());
        if heads.len() < 2 {
            continue;
        }
        let part = cx.mergers[fi].partition(&heads);
        for b in part.branches.iter().filter(|b| fg.graph.node(b.root).stamp == stamp) {
            let won = fg.graph.anc_of(part.winners.iter().copied()).minus(&fg.graph.anc_of(b.versions.iter()));
            for &v in &nodes {
                let a = fg.graph.anc(v);
                if !a.intersect(&b.versions).is_empty() && a.intersect(&won).is_empty() {
                    gone.insert(v);
                }
            }
        }
    }
    (gone, probes)
}

fn resolve_x(row: &Row, gdots: &BTreeSet<Cid>) -> Map<String, Value> {
    row.x.iter().filter_map(|(k, h)| lww_weak(h, gdots).map(|v| (k.clone(), v.value))).collect()
}

fn plain_regs(s: &State, key: &EntityKey) -> BTreeMap<&'static str, Value> {
    let row = s.rows.get(key);
    let gdots = generating_dots(s, key);
    registers(key.0)
        .iter()
        .filter(|spec| !spec.kind.is_text() && spec.kind != RegisterKind::Marks)
        .map(|spec| {
            let v = row.and_then(|r| r.regs.get(spec.name)).and_then(|h| resolve_weak(spec.kind, h, &gdots));
            (spec.name, v.unwrap_or_else(|| default_value(key.0, spec.name)))
        })
        .collect()
}

/// Row fields from resolved registers: a one-field register by its name, a group by its members.
fn flatten(t: EntityType, regs: &BTreeMap<&'static str, Value>, out: &mut Map<String, Value>) {
    for spec in registers(t) {
        let Some(v) = regs.get(spec.name) else { continue };
        if spec.fields.len() == 1 && spec.fields[0] == spec.name {
            out.insert(spec.name.to_string(), v.clone());
        } else {
            for f in spec.fields {
                out.insert(f.to_string(), v.get(*f).cloned().unwrap_or(Value::Null));
            }
        }
    }
}

fn stamps(fg: &FieldGraph, nodes: &[usize]) -> Value {
    let mut ss: Vec<Stamp> = nodes.iter().map(|&n| fg.graph.node(n).stamp).collect();
    ss.sort();
    ss.dedup();
    Value::Array(ss.into_iter().map(|s| Value::String(s.to_string())).collect())
}

/// §7.6: the merged text of a head set, or the winner group, a divider and each losing branch.
fn divider_text(m: &Merger, heads: &[usize]) -> String {
    if heads.len() == 1 {
        return m.graph.node(heads[0]).text.clone();
    }
    if let Some(t) = m.merged(heads) {
        return t;
    }
    let p = m.partition(heads);
    let mut parts = vec![p.shown];
    for b in &p.branches {
        parts.push(divider_text(m, &b.heads));
    }
    parts.join(DIVIDER)
}

/// SY75: a projected task row that is open and active (not trashed), so that its shown date rolls. Decided on the
/// projected row, not on a typed row read from it: a status word this build does not know is not `open` here,
/// and a `deleted_at` that is not null is not active, whatever a typed reader makes of them. A store that keeps
/// its rows unrolled keeps this answer beside each row and rolls by it.
pub fn rollable(row: &Map<String, Value>) -> bool {
    row.get("status").and_then(Value::as_str) == Some("open") && row.get("deleted_at").is_none_or(Value::is_null)
}

/// SY75, the rollover as a display rule: an open, active (not trashed) task scheduled before `day` shows `day`.
/// `row` is a projected task row; true when its `scheduled_at` was replaced. `project` applies this to every task
/// when it is given a `local_day`; a store that keeps its rows unrolled (`project(.., None)`) applies it when a row
/// leaves, and gets the same row.
pub fn roll(row: &mut Map<String, Value>, day: &str) -> bool {
    if rollable(row)
        && let Some(d) = row.get("scheduled_at").and_then(Value::as_str)
        && d < day
    {
        row.insert("scheduled_at".into(), json!(day));
        return true;
    }
    false
}

fn finish(mut cx: Ctx, preds: &BTreeMap<EntityKey, Vec<EntityKey>>, local_day: Option<&str>) -> Projection {
    let s = cx.s;
    let ix = cx.ix;
    let dead = |t: EntityType, id: &str| s.is_dead(t, id);
    let mut out = Projection { copy_probes: std::mem::take(&mut cx.probes), ..Projection::default() };

    // Visibility of tasks (SP28): a stored row unless purged; an unwritten copy while its original is visible.
    let mut visible: BTreeMap<String, bool> = BTreeMap::new();
    for id in &cx.order {
        let c = &cx.calcs[id];
        let has_row = s.rows.contains_key(&(EntityType::Task, id.clone()));
        let v = !dead(EntityType::Task, id) && (has_row || (c.derived && c.parent.as_ref().is_some_and(|p| visible.get(p).copied().unwrap_or(false))));
        visible.insert(id.clone(), v);
    }
    let task_visible = |id: &str| visible.get(id).copied().unwrap_or(false);

    // §7.7: derived marks on both tasks of each copy, minus the cleared set.
    let mut marks: BTreeMap<String, BTreeMap<Stamp, (String, BTreeSet<TextField>)>> = BTreeMap::new();
    for id in &cx.order {
        for (cid, pc) in &cx.calcs[id].copies {
            let root = pc.root.expect("a copy has a root");
            out.copies.insert(
                cid.clone(),
                CopyInfo {
                    original: id.clone(),
                    root,
                    fields: pc.fields.clone(),
                    branch_heads: pc.heads.clone(),
                    branch_versions: pc.versions.clone(),
                    materialized: s.rows.contains_key(&(EntityType::Task, cid.clone())),
                    visible: task_visible(cid),
                },
            );
            for (a, b) in [(id, cid), (cid, id)] {
                if !s.cleared.contains(&(a.clone(), root)) {
                    let e = marks.entry(a.clone()).or_default().entry(root).or_insert_with(|| (b.clone(), BTreeSet::new()));
                    e.1.extend(pc.fields.iter().copied());
                }
            }
        }
    }

    // Split paths (SP25).
    for id in &cx.order {
        let mut path = vec![id.clone()];
        let mut cur = id.clone();
        let mut guard = BTreeSet::from([id.clone()]);
        while let Some(p) = cx.calcs[&cur].regs.get("split_from").and_then(Value::as_str).map(str::to_string) {
            if !guard.insert(p.clone()) || !cx.calcs.contains_key(&p) {
                if !path.contains(&p) {
                    path.push(p);
                }
                break;
            }
            path.push(p.clone());
            cur = p;
        }
        path.reverse();
        out.split_paths.insert(id.clone(), path);
    }

    // Tasks: rows, repairs (RP1, RP2) and rollover (SY75).
    let mut hidden: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    for id in &cx.order {
        if !task_visible(id) {
            // A converted task's notes must show in its successor, so they are not "gone"; its title went into
            // the project's LWW title, where title history does not continue.
            let converted = cx.eff.get(&(EntityType::Task, id.clone())).and_then(|t| t.successor.as_ref()).is_some_and(|(st, sid)| !dead(*st, sid));
            for (fi, h) in hidden.iter_mut().enumerate() {
                if !converted || FIELDS[fi] == TextField::Title {
                    h.extend(cx.calcs[id].text[fi].1.iter().copied());
                }
            }
            continue;
        }
        let c = &cx.calcs[id];
        let mut row = Map::new();
        row.insert("id".into(), json!(id));
        let mut regs = c.regs.clone();
        if let Some(b) = regs.get_mut("bucket")
            && let Some(o) = b.as_object_mut()
        {
            let pid = o.get("project_id").and_then(Value::as_str).map(str::to_string);
            if pid.is_some_and(|p| dead(EntityType::Project, &p)) {
                let open = o.get("scheduled_at").is_none_or(Value::is_null) && !o.get("is_someday").and_then(Value::as_bool).unwrap_or(false);
                o.insert("project_id".into(), Value::Null);
                o.insert("is_inbox".into(), json!(open));
                regs.insert("section_id", Value::Null);
            }
        }
        if regs.get("section_id").and_then(Value::as_str).is_some_and(|sid| dead(EntityType::Section, sid)) {
            regs.insert("section_id", Value::Null);
        }
        flatten(EntityType::Task, &regs, &mut row);
        if let Some(day) = local_day {
            roll(&mut row, day);
        }
        for (fi, name) in [(0, "title"), (1, "notes")] {
            row.insert(name.into(), json!(c.text[fi].0));
            row.insert(format!("{name}_versions"), stamps(cx.fg[fi], &c.text[fi].1));
            for &n in &c.text[fi].1 {
                out.displayed.insert(cx.fg[fi].refs[n].clone());
                out.displayed_on.entry((EntityType::Task, id.clone())).or_default().insert(cx.fg[fi].refs[n].clone());
            }
        }
        let conflicts: Vec<Value> = marks
            .get(id)
            .into_iter()
            .flatten()
            .map(|(mid, (with, fields))| {
                let partner = if !task_visible(with) {
                    "purged"
                } else if cx.calcs[with].regs.get("deleted_at").is_some_and(|d| !d.is_null()) {
                    "trashed"
                } else {
                    "active"
                };
                json!({
                    "id": mid.to_string(),
                    "with_task_id": with,
                    "fields": fields.iter().map(|f| f.as_str()).collect::<Vec<_>>(),
                    "partner_state": partner,
                })
            })
            .collect();
        row.insert("conflicts".into(), Value::Array(conflicts));
        if !c.x.is_empty() {
            row.insert("x".into(), Value::Object(c.x.clone()));
        }
        out.tasks.insert(id.clone(), row);
    }

    // Projects (§7.6, SY71, SY72) and areas.
    let past = |d: &Cid, w: &Cid| ix.in_past(d, w);
    for (key, row) in &s.rows {
        if !matches!(key.0, EntityType::Project | EntityType::Area) {
            continue;
        }
        if dead(key.0, &key.1) {
            // A purged project's or area's notes are gone with it (SY62): what it would show is hidden coverage.
            let own: Vec<usize> = cx.fg[1].by_owner.get(key).cloned().unwrap_or_default();
            hidden[1].extend(cx.fg[1].graph.heads(own.iter().copied()));
            continue;
        }
        let mut regs = plain_regs(s, key);
        let mut notes_nodes: Vec<usize> = cx.fg[1].by_owner.get(key).cloned().unwrap_or_default();
        if key.0 == EntityType::Project {
            let mut cands = Heads::default();
            for h in row.regs.get("title").into_iter().flat_map(|h| h.iter()) {
                cands.insert(h.clone());
            }
            for p in preds.get(key).into_iter().flatten() {
                let purge = cx.eff[p].dot;
                match p.0 {
                    EntityType::Task => {
                        // SY71 over assigned(T, f): T's own versions and a branch handed to T as a copy (SP21),
                        // so an unaware device's redirected edit of a converted copy reaches the project.
                        let assigned = |fi: usize| -> Vec<usize> {
                            match cx.calcs.get(&p.1) {
                                Some(c) => c.assigned[fi].iter().collect(),
                                None => cx.fg[fi].by_owner.get(p).cloned().unwrap_or_default(),
                            }
                        };
                        for n in assigned(0) {
                            let r = &cx.fg[0].refs[n];
                            if !past(&r.dot, &purge) {
                                cands.insert(Head { value: json!(cx.fg[0].graph.node(n).text), stamp: r.stamp, dot: r.dot });
                            }
                        }
                        for n in assigned(1) {
                            if !past(&cx.fg[1].refs[n].dot, &purge) {
                                notes_nodes.push(n);
                            }
                        }
                    }
                    EntityType::Section => {
                        for h in s.rows.get(p).and_then(|r| r.regs.get("title")).into_iter().flat_map(|h| h.iter()) {
                            if !past(&h.dot, &purge) {
                                cands.insert(h.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            // Causal maxima among the candidates, then LWW.
            let all: Vec<Head> = cands.iter().cloned().collect();
            let mut maxima = Heads::default();
            for h in &all {
                if !all.iter().any(|o| o.dot != h.dot && past(&h.dot, &o.dot)) {
                    maxima.insert(h.clone());
                }
            }
            if let Some(w) = maxima.resolve_lww() {
                regs.insert("title", w.value.clone());
            }
        }
        let heads = cx.fg[1].graph.heads(notes_nodes.iter().copied());
        let text = if heads.is_empty() { String::new() } else { divider_text(cx.mergers[1], &heads) };
        for &n in &heads {
            out.displayed.insert(cx.fg[1].refs[n].clone());
            out.displayed_on.entry(key.clone()).or_default().insert(cx.fg[1].refs[n].clone());
        }
        let mut obj = Map::new();
        obj.insert("id".into(), json!(key.1));
        flatten(key.0, &regs, &mut obj);
        obj.insert("notes".into(), json!(text));
        obj.insert("notes_versions".into(), stamps(cx.fg[1], &heads));
        let x = resolve_x(row, &generating_dots(s, key));
        if !x.is_empty() {
            obj.insert("x".into(), Value::Object(x));
        }
        if key.0 == EntityType::Project {
            out.projects.insert(key.1.clone(), obj);
        } else {
            out.areas.insert(key.1.clone(), obj);
        }
    }

    // Sections (RP3), tags, devices.
    for (key, row) in &s.rows {
        if dead(key.0, &key.1) {
            continue;
        }
        let target = match key.0 {
            EntityType::Section => &mut out.sections,
            EntityType::Tag => &mut out.tags,
            EntityType::Device => &mut out.devices,
            _ => continue,
        };
        let regs = plain_regs(s, key);
        if key.0 == EntityType::Section && regs.get("project_id").and_then(Value::as_str).is_some_and(|p| dead(EntityType::Project, p)) {
            continue;
        }
        let mut obj = Map::new();
        obj.insert("id".into(), json!(key.1));
        flatten(key.0, &regs, &mut obj);
        let x = resolve_x(row, &generating_dots(s, key));
        if !x.is_empty() {
            obj.insert("x".into(), Value::Object(x));
        }
        target.insert(key.1.clone(), obj);
    }

    // Checklist items (SP23, RP4).
    let mut item_regs: BTreeMap<String, BTreeMap<&'static str, Value>> = BTreeMap::new();
    let mut by_task: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in s.rows.keys().filter(|k| k.0 == EntityType::ChecklistItem) {
        if dead(key.0, &key.1) {
            continue;
        }
        let regs = plain_regs(s, key);
        let tid = regs.get("task_id").and_then(Value::as_str).unwrap_or("").to_string();
        by_task.entry(tid).or_default().push(key.1.clone());
        item_regs.insert(key.1.clone(), regs);
    }
    for id in &cx.order {
        let c = &cx.calcs[id];
        if !c.derived || s.rows.contains_key(&(EntityType::Task, id.clone())) {
            continue;
        }
        let Some(p) = &c.parent else { continue };
        for iid in by_task.get(p).cloned().unwrap_or_default() {
            let i2 = split_item_id(id, &iid);
            out.derived_items.insert(i2.clone(), id.clone());
            if dead(EntityType::ChecklistItem, &i2) {
                continue;
            }
            let own = s.rows.get(&(EntityType::ChecklistItem, i2.clone()));
            let base = &item_regs[&iid];
            let mut regs = BTreeMap::new();
            for spec in registers(EntityType::ChecklistItem) {
                let v = own.and_then(|r| r.regs.get(spec.name)).and_then(|h| resolve(spec.kind, h)).or_else(|| base.get(spec.name).cloned());
                regs.insert(spec.name, v.unwrap_or_else(|| default_value(EntityType::ChecklistItem, spec.name)));
            }
            regs.insert("task_id", json!(id));
            if let Some(old) = item_regs.get(&i2).and_then(|r| r.get("task_id")).and_then(Value::as_str).map(str::to_string) {
                if let Some(list) = by_task.get_mut(&old) {
                    list.retain(|x| x != &i2);
                }
            }
            by_task.entry(id.clone()).or_default().push(i2.clone());
            item_regs.insert(i2, regs);
        }
    }
    for (iid, regs) in &item_regs {
        let tid = regs.get("task_id").and_then(Value::as_str).unwrap_or("");
        if !task_visible(tid) || by_task.get(tid).is_none_or(|l| !l.contains(iid)) {
            continue;
        }
        let mut obj = Map::new();
        obj.insert("id".into(), json!(iid));
        flatten(EntityType::ChecklistItem, regs, &mut obj);
        out.checklist_items.insert(iid.clone(), obj);
    }

    // Tag relations (SP24, RP4).
    // RP7: a relation owned by a copy reads its owner's generating dots.
    let owner_type = |r: Relation| match r {
        Relation::TaskTags => EntityType::Task,
        Relation::ProjectTags => EntityType::Project,
        Relation::AreaTags => EntityType::Area,
    };
    let mut rels: BTreeMap<RelationKey, Value> = s
        .relations
        .iter()
        .filter_map(|(k, h)| lww_weak(h, &generating_dots(s, &(owner_type(k.relation), k.owner.clone()))).map(|v| (k.clone(), v.value)))
        .collect();
    for id in &cx.order {
        let c = &cx.calcs[id];
        if !c.derived || s.rows.contains_key(&(EntityType::Task, id.clone())) {
            continue;
        }
        let Some(p) = &c.parent else { continue };
        let inherited: Vec<(String, Value)> =
            rels.iter().filter(|(k, _)| k.relation == Relation::TaskTags && &k.owner == p).map(|(k, v)| (k.tag.clone(), v.clone())).collect();
        for (tag, v) in inherited {
            rels.entry(RelationKey { relation: Relation::TaskTags, owner: id.clone(), tag }).or_insert(v);
        }
    }
    for (k, v) in rels {
        let owner_ok = match k.relation {
            Relation::TaskTags => task_visible(&k.owner),
            Relation::ProjectTags => out.projects.contains_key(&k.owner),
            Relation::AreaTags => out.areas.contains_key(&k.owner),
        };
        if v.is_object() && owner_ok && !dead(EntityType::Tag, &k.tag) {
            out.relations.insert(k, v);
        }
    }

    // Positions (SP25, RP4).
    let mut lists: BTreeMap<String, Vec<(EntityType, String, String, bool)>> = BTreeMap::new();
    // A task's own position register in a list, a key or null (removed from the list). Only a task with no
    // register there inherits its `split_from`'s (SP25): a copy taken out of a list stays out of it.
    let mut own_task: BTreeMap<String, BTreeMap<String, Option<String>>> = BTreeMap::new();
    for (PositionKey { list_id, entity_type, entity_id }, h) in &s.positions {
        // RP7: a position of a copy reads the copy's generating dots.
        let Some(head) = lww_weak(h, &generating_dots(s, &(*entity_type, entity_id.clone()))) else { continue };
        let key = head.value.as_str().map(str::to_string);
        if *entity_type == EntityType::Task {
            own_task.entry(list_id.clone()).or_default().insert(entity_id.clone(), key);
            continue;
        }
        let Some(key) = key else { continue };
        let ok = match entity_type {
            EntityType::Project => out.projects.contains_key(entity_id),
            EntityType::Area => out.areas.contains_key(entity_id),
            EntityType::Section => out.sections.contains_key(entity_id),
            EntityType::Tag => out.tags.contains_key(entity_id),
            EntityType::ChecklistItem => out.checklist_items.contains_key(entity_id),
            et => !dead(*et, entity_id),
        };
        if ok {
            lists.entry(list_id.clone()).or_default().push((*entity_type, entity_id.clone(), key, false));
        }
    }
    for (list, own) in &own_task {
        for id in &cx.order {
            if !task_visible(id) {
                continue;
            }
            let path = &out.split_paths[id];
            if let Some((i, Some(k))) = path.iter().rev().enumerate().find_map(|(i, a)| own.get(a).map(|k| (i, k))) {
                lists.entry(list.clone()).or_default().push((EntityType::Task, id.clone(), k.clone(), i > 0));
            }
        }
    }
    let empty = Vec::new();
    for (list, mut entries) in lists {
        entries.sort_by(|a, b| {
            let pa = if a.0 == EntityType::Task { out.split_paths.get(&a.1).unwrap_or(&empty) } else { &empty };
            let pb = if b.0 == EntityType::Task { out.split_paths.get(&b.1).unwrap_or(&empty) } else { &empty };
            a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)).then_with(|| pa.cmp(pb)).then_with(|| a.1.cmp(&b.1))
        });
        out.positions.insert(list, entries);
    }

    // Members (§4.6).
    out.members = s.hellos.keys().filter(|d| !s.retired.contains_key(d)).copied().collect();

    // Coverage: anc* of every displayed version (P8).
    for fi in 0..2 {
        let fg = cx.fg[fi];
        let nodes: Vec<usize> = (0..fg.refs.len()).filter(|&n| out.displayed.contains(&fg.refs[n])).collect();
        let anc = fg.graph.anc_of(nodes);
        out.coverage.extend(anc.iter().map(|n| fg.refs[n].clone()));
        let gone = fg.graph.anc_of(hidden[fi].iter().chain(cx.superseded[fi].iter()).copied());
        out.hidden_coverage.extend(gone.iter().map(|n| fg.refs[n].clone()));
        debug_assert_eq!(fg.field, FIELDS[fi]);
    }
    cx.calcs.clear();
    out
}

impl Projection {
    pub fn to_json(&self) -> Value {
        let rows = |m: &BTreeMap<String, Map<String, Value>>| Value::Array(m.values().map(|r| Value::Object(r.clone())).collect());
        let rel = |r: Relation, owner_key: &str| -> Value {
            Value::Array(
                self.relations
                    .iter()
                    .filter(|(k, _)| k.relation == r)
                    .map(|(k, v)| json!({ owner_key: k.owner, "tag_id": k.tag, "position": v.get("position").cloned().unwrap_or(Value::Null) }))
                    .collect(),
            )
        };
        let positions: Map<String, Value> = self
            .positions
            .iter()
            .map(|(l, es)| (l.clone(), Value::Array(es.iter().map(|(t, id, k, inh)| json!([t.as_str(), id, k, inh])).collect())))
            .collect();
        let copies: Vec<Value> = self
            .copies
            .iter()
            .map(|(id, c)| {
                json!({
                    "id": id, "original": c.original, "root": c.root.to_string(),
                    "fields": c.fields.iter().map(|f| f.as_str()).collect::<Vec<_>>(),
                    "materialized": c.materialized, "visible": c.visible,
                })
            })
            .collect();
        json!({
            "tasks": rows(&self.tasks),
            "projects": rows(&self.projects),
            "sections": rows(&self.sections),
            "areas": rows(&self.areas),
            "tags": rows(&self.tags),
            "checklist_items": rows(&self.checklist_items),
            "devices": rows(&self.devices),
            "task_tags": rel(Relation::TaskTags, "task_id"),
            "project_tags": rel(Relation::ProjectTags, "project_id"),
            "area_tags": rel(Relation::AreaTags, "area_id"),
            "positions": Value::Object(positions),
            "members": self.members.iter().map(|d| Value::String(d.to_string())).collect::<Vec<_>>(),
            "copies": copies,
        })
    }
}
