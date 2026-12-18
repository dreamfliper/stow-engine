//! The batch reference of P2 (`docs/spec.md` §19.3): the state of a set of changes computed from
//! scratch, with no incremental state, and a separately written partition of a version graph. It shares no
//! code with `causal.rs`, `state.rs` or `text.rs`: causal pasts are explicit sets, heads are the maximal writes
//! found by comparing every pair, and the partition follows the SP2-SP5 definitions on plain sets. Only diff3
//! and the value types are shared.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::change::{Body, Cid, Header, Op, SetValue};
use super::diff3::{self, Merge};
use super::hlc::Stamp;
use super::register::{Head, Heads, PositionKey, RelationKey, TextVersion, Tombstone};
use super::schema::{Kind, Schema, TextMerge};
use super::state::{Row, State};

/// The causal past of every change of the set (itself included), by explicit set union over `prev` and deps.
pub fn pasts<S: Schema>(changes: &BTreeMap<Cid, (Header, Body<S>)>) -> BTreeMap<Cid, BTreeSet<Cid>> {
    fn past_of<S: Schema>(c: &Cid, ch: &BTreeMap<Cid, (Header, Body<S>)>, memo: &mut BTreeMap<Cid, BTreeSet<Cid>>) -> BTreeSet<Cid> {
        if let Some(p) = memo.get(c) {
            return p.clone();
        }
        let mut out = BTreeSet::from([*c]);
        if let Some((h, _)) = ch.get(c) {
            let preds: Vec<Cid> = h.prev.into_iter().chain(h.deps.iter().map(|d| d.cid)).collect();
            for p in preds {
                out.extend(past_of(&p, ch, memo));
            }
        }
        memo.insert(*c, out.clone());
        out
    }
    let mut memo = BTreeMap::new();
    for c in changes.keys() {
        past_of(c, changes, &mut memo);
    }
    memo.retain(|c, _| changes.contains_key(c));
    memo
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum RegKey<S: Schema> {
    Row(S::Entity, String, String),
    X(S::Entity, String, String),
    Rel(RelationKey<S>),
    Pos(PositionKey<S>),
}

/// The state of a causally closed set of changes, from scratch.
pub fn batch_state<S: Schema>(changes: &BTreeMap<Cid, (Header, Body<S>)>) -> State<S> {
    let past = pasts(changes);
    let mut writes: BTreeMap<RegKey<S>, BTreeMap<Cid, Head>> = BTreeMap::new();
    let mut s = State::default();
    for (cid, (h, body)) in changes {
        for op in &body.ops {
            let mut write = |k: RegKey<S>, v: Value| {
                // Within one change, a later op on the same register replaces an earlier one.
                writes.entry(k).or_default().insert(*cid, Head { value: v, stamp: h.hlc, dot: *cid });
            };
            match op {
                Op::Set { t, id, v } => {
                    s.rows.entry((*t, id.clone())).or_insert_with(Row::default);
                    for (name, val) in v {
                        match val {
                            SetValue::Text(op) => {
                                s.rows.get_mut(&(*t, id.clone())).expect("inserted").text.entry(name.clone()).or_default().insert(TextVersion {
                                    stamp: h.hlc,
                                    text: op.text.clone(),
                                    parents: op.base.clone(),
                                    dot: *cid,
                                });
                            }
                            SetValue::Plain(p) if S::slot(*t, name).is_some() => write(RegKey::Row(*t, id.clone(), name.clone()), p.clone()),
                            SetValue::Plain(p) => write(RegKey::X(*t, id.clone(), name.clone()), p.clone()),
                        }
                    }
                }
                Op::Rel { key, v } => write(RegKey::Rel(key.clone()), v.clone()),
                Op::Pos { key, v } => write(RegKey::Pos(key.clone()), v.clone().map(Value::String).unwrap_or(Value::Null)),
                Op::Purge { t, id, successor } => {
                    s.tombstones.entry((*t, id.clone())).or_default().insert(Tombstone {
                        t: *t,
                        id: id.clone(),
                        stamp: h.hlc,
                        dot: *cid,
                        successor: successor.clone(),
                    });
                }
                Op::Clear { task, mark } => {
                    s.cleared.insert((task.clone(), *mark));
                }
                Op::Hello => {
                    s.hellos.entry(h.device).or_default().insert(*cid);
                }
                Op::Retire { device } => {
                    s.retired.entry(*device).or_default().insert(*cid);
                }
                Op::Checkpoint { cuts } => {
                    s.checkpoints.entry(*cid).or_default().extend(cuts.iter().cloned());
                }
            }
        }
    }
    for (k, ws) in writes {
        let mut heads = Heads::default();
        for (c, w) in &ws {
            let superseded = ws.keys().any(|o| o != c && past.get(o).is_some_and(|p| p.contains(c)));
            if !superseded {
                heads.insert(w.clone());
            }
        }
        match k {
            RegKey::Row(t, id, name) => {
                s.rows.entry((t, id)).or_default().regs.insert(name, heads);
            }
            RegKey::X(t, id, name) => {
                s.rows.entry((t, id)).or_default().x.insert(name, heads);
            }
            RegKey::Rel(key) => {
                s.relations.insert(key, heads);
            }
            RegKey::Pos(key) => {
                s.positions.insert(key, heads);
            }
        }
    }
    // GC-2 from the definition: a version is absent when some checkpoint's past holds its change and one of that
    // checkpoint's cuts names its register with a greater stamp.
    for (row_key, row) in s.rows.iter_mut() {
        for (field, vs) in row.text.iter_mut() {
            vs.retain(|v| {
                !s.checkpoints.iter().any(|(c, cuts)| {
                    cuts.iter().any(|k| (k.t, &k.id) == (row_key.0, &row_key.1) && k.field.as_str() == field && v.stamp < k.stamp)
                        && past.get(c).is_some_and(|p| p.contains(&v.dot))
                })
            });
        }
        row.text.retain(|_, vs| !vs.is_empty());
    }
    s.rows.retain(|_, r| !r.is_empty());
    s
}

/// A version for the naive partition: parents by stamp within one set of versions.
#[derive(Debug, Clone)]
pub struct NaiveVersion {
    pub stamp: Stamp,
    pub text: String,
    pub parents: BTreeSet<Stamp>,
    /// The position of the entity holding the version in the lineage the set was gathered over (0 = the entity
    /// itself, 1 = its `split_from`, ...). TX1 resolves a parent stamp of a version at `level` to the versions with
    /// that stamp on the first entity at `level` or after that holds it (both, when two are there: a fork). With
    /// one entity, every level is 0 and a stamp names every version that has it.
    pub level: usize,
}

/// The partition of one entity's versions by the definitions of TX1-TX7 and SP2-SP5 on plain sets: the
/// displayed stamps, the shown text, and the losing branches' root stamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NaivePartition {
    pub displayed: BTreeSet<Stamp>,
    pub shown: String,
    pub roots: BTreeSet<Stamp>,
}

struct Naive<'a> {
    v: &'a [NaiveVersion],
    field: TextMerge,
    anc: Vec<BTreeSet<usize>>,
}

impl Naive<'_> {
    fn key(&self, i: usize) -> (Stamp, &[u8], usize) {
        (self.v[i].stamp, self.v[i].text.as_bytes(), i)
    }

    fn anc_of(&self, xs: &BTreeSet<usize>) -> BTreeSet<usize> {
        xs.iter().flat_map(|x| self.anc[*x].iter().copied()).collect()
    }

    fn heads(&self, xs: &BTreeSet<usize>) -> BTreeSet<usize> {
        xs.iter().copied().filter(|x| !xs.iter().any(|y| y != x && self.anc[*y].contains(x))).collect()
    }

    fn minimal(&self, xs: &BTreeSet<usize>) -> BTreeSet<usize> {
        xs.iter().copied().filter(|x| !self.anc[*x].iter().any(|a| a != x && xs.contains(a))).collect()
    }

    fn smallest(&self, xs: &BTreeSet<usize>) -> usize {
        *xs.iter().min_by(|a, b| self.key(**a).cmp(&self.key(**b))).expect("non-empty")
    }

    fn base(&self, x: &BTreeSet<usize>, y: &BTreeSet<usize>) -> String {
        let common: BTreeSet<usize> = self.anc_of(x).intersection(&self.anc_of(y)).copied().collect();
        let m = self.heads(&common);
        if m.is_empty() {
            return String::new();
        }
        self.merged(&m).unwrap_or_else(|| {
            let g = m.iter().max_by(|a, b| self.key(**a).cmp(&self.key(**b))).expect("non-empty");
            self.v[*g].text.clone()
        })
    }

    fn merged(&self, s: &BTreeSet<usize>) -> Option<String> {
        let mut order: Vec<usize> = s.iter().copied().collect();
        order.sort_by(|a, b| self.key(*a).cmp(&self.key(*b)));
        let mut acc = BTreeSet::from([order[0]]);
        let mut t = self.v[order[0]].text.clone();
        for &si in &order[1..] {
            let next = match self.field {
                TextMerge::Equal => (self.v[si].text == t).then(|| t.clone()),
                TextMerge::Diff3 => match diff3::merge(&self.base(&acc, &BTreeSet::from([si])), &t, &self.v[si].text) {
                    Merge::Clean(m) => Some(m),
                    Merge::Conflict(_) => None,
                },
            };
            t = next?;
            acc.insert(si);
        }
        Some(t)
    }

    /// SP3: the winner group and the losing heads in rank order.
    fn split(&self, h: &BTreeSet<usize>) -> (BTreeSet<usize>, Vec<usize>) {
        let order = self.rank(h);
        let mut g = BTreeSet::from([order[0]]);
        let mut losers = Vec::new();
        for &x in &order[1..] {
            let mut cand = g.clone();
            cand.insert(x);
            if self.merged(&cand).is_some() {
                g = cand;
            } else {
                losers.push(x);
            }
        }
        (g, losers)
    }

    fn rank(&self, h: &BTreeSet<usize>) -> Vec<usize> {
        if h.len() == 1 {
            return h.iter().copied().collect();
        }
        let mut common: Option<BTreeSet<usize>> = None;
        for x in h {
            common = Some(match common {
                None => self.anc[*x].clone(),
                Some(c) => c.intersection(&self.anc[*x]).copied().collect(),
            });
        }
        let o = self.heads(&common.unwrap_or_default());
        let above = self.anc_of(&o);
        let mut groups: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for x in h {
            let side: BTreeSet<usize> = self.anc[*x].difference(&above).copied().collect();
            groups.entry(self.smallest(&self.minimal(&side))).or_default().insert(*x);
        }
        let mut roots: Vec<usize> = groups.keys().copied().collect();
        roots.sort_by(|a, b| self.key(*b).cmp(&self.key(*a)));
        roots.iter().flat_map(|r| self.rank(&groups[r])).collect()
    }
}

pub fn naive_partition(versions: &[NaiveVersion], field: impl Into<TextMerge>) -> Option<NaivePartition> {
    let all: BTreeSet<usize> = (0..versions.len()).collect();
    naive_partition_of(versions, &all, field)
}

/// `naive_partition` of the versions `assigned` (indexes into `versions`), with every other version of `versions`
/// available as an ancestor only: a copy's handed branch and its own versions, over its lineage (SP21).
pub fn naive_partition_of(versions: &[NaiveVersion], assigned: &BTreeSet<usize>, field: impl Into<TextMerge>) -> Option<NaivePartition> {
    naive_partition_purged(versions, assigned, field, &[])
}

/// `naive_partition_of` with SP30: `purged` lists, per purged copy of the entity (plain purge, no successor), the root
/// stamp the copy's id derives from and the versions (indexes) in the causal past of its purge. Each one's branch in
/// the partition of the past is removed from `assigned`, with every version whose ancestry meets that branch and
/// not the winner side above the common ancestry.
pub fn naive_partition_purged(versions: &[NaiveVersion], assigned: &BTreeSet<usize>, field: impl Into<TextMerge>, purged: &[(Stamp, BTreeSet<usize>)]) -> Option<NaivePartition> {
    if assigned.is_empty() {
        return None;
    }
    // TX1's shared stamps (rules 4): a version of the entity itself (level 0) also names the versions with the stamp
    // further down the lineage that the entity is assigned (a branch handed to it). Versions of the entities further
    // down use the first level only: their own assigned sets are not known here.
    fn anc(
        i: usize,
        v: &[NaiveVersion],
        assigned: &BTreeSet<usize>,
        memo: &mut BTreeMap<usize, BTreeSet<usize>>,
        stack: &mut BTreeSet<usize>,
    ) -> BTreeSet<usize> {
        if let Some(a) = memo.get(&i) {
            return a.clone();
        }
        stack.insert(i);
        let mut out = BTreeSet::from([i]);
        for p in &v[i].parents {
            let Some(level) = v.iter().filter(|w| w.stamp == *p && w.level >= v[i].level).map(|w| w.level).min() else { continue };
            for (j, w) in v.iter().enumerate() {
                let shared = v[i].level == 0 && w.level > level && assigned.contains(&j);
                if w.stamp == *p && (w.level == level || shared) && !stack.contains(&j) {
                    out.extend(anc(j, v, assigned, memo, stack));
                }
            }
        }
        stack.remove(&i);
        memo.insert(i, out.clone());
        out
    }
    let mut memo = BTreeMap::new();
    let anc_sets: Vec<BTreeSet<usize>> = (0..versions.len()).map(|i| anc(i, versions, assigned, &mut memo, &mut BTreeSet::new())).collect();
    let n = Naive { v: versions, field: field.into(), anc: anc_sets };
    // SP30 on plain sets.
    let mut gone: BTreeSet<usize> = BTreeSet::new();
    for (root, past) in purged {
        let before: BTreeSet<usize> = assigned.intersection(past).copied().collect();
        let h = n.heads(&before);
        if h.len() < 2 {
            continue;
        }
        let (g, losers) = n.split(&h);
        let won = n.anc_of(&g);
        let branch: BTreeSet<usize> = losers
            .iter()
            .map(|l| n.anc[*l].difference(&won).copied().collect::<BTreeSet<usize>>())
            .filter(|side| versions[n.smallest(&n.minimal(side))].stamp == *root)
            .flatten()
            .collect();
        let winner_side: BTreeSet<usize> = won.difference(&n.anc_of(&branch)).copied().collect();
        for v in assigned {
            if !n.anc[*v].is_disjoint(&branch) && n.anc[*v].is_disjoint(&winner_side) {
                gone.insert(*v);
            }
        }
    }
    let live: BTreeSet<usize> = assigned.difference(&gone).copied().collect();
    let assigned = if live.is_empty() { assigned } else { &live };
    let h = n.heads(assigned);
    let (g, losers) = n.split(&h);
    let won = n.anc_of(&g);
    let roots = losers
        .iter()
        .map(|l| {
            let side: BTreeSet<usize> = n.anc[*l].difference(&won).copied().collect();
            versions[n.smallest(&n.minimal(&side))].stamp
        })
        .collect();
    Some(NaivePartition {
        displayed: g.iter().map(|i| versions[*i].stamp).collect(),
        shown: n.merged(&g).expect("the winner group merges"),
        roots,
    })
}
