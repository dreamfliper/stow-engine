//! Register and value types of the sync format: the multi-value register with dots, text versions, tombstones,
//! and the keys of relation and position registers. Which registers an entity has is the schema's (`Schema::slot`).
//!
//! A plain register holds a set of **heads**, each a value with the stamp and the dot (the writing change's
//! `cid`) that wrote it. A write removes the heads in its causal past and adds itself, so the heads are the writes
//! nothing else in the set causally follows, whatever order the writes arrived in. Last-writer-wins
//! (`LwwValue::merge`, `Heads::resolve_lww`) and the greatest value (`merge_max`, `Heads::resolve_max`) only
//! *resolve* concurrent heads, when the state is read. Text registers are version graphs (`TextVersion`, `TextOp`
//! with a base set); `text.rs` has their ancestry, merge and ranking.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::change::Cid;
use super::hlc::Stamp;
use super::schema::{Kind, Schema};

/// A plain register's value with the stamp that wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct LwwValue {
    pub value: Value,
    pub stamp: Stamp,
}

impl LwwValue {
    /// Last writer wins. Equal stamps carry equal values by construction (SY25); if they ever did not, the
    /// value with the greater canonical JSON text wins, so the merge is commutative in every case.
    pub fn merge(&self, other: &LwwValue) -> LwwValue {
        let take_other = match other.stamp.cmp(&self.stamp) {
            Ordering::Greater => true,
            Ordering::Less => false,
            Ordering::Equal => canonical_json(&other.value) > canonical_json(&self.value),
        };
        if take_other { other.clone() } else { self.clone() }
    }
}

/// The `max` register: the greater instant (byte order) wins, so `updated_at` never goes back.
pub fn merge_max<'a>(a: &'a str, b: &'a str) -> &'a str {
    if b > a { b } else { a }
}

/// JSON text with object keys sorted at every level and no whitespace: a total, stable order on values.
/// Strings are escaped as `serde_json` does (`"`, `\`, `\n`, `\r`, `\t`, `\b`, `\f`, other control characters
/// as `\u00XX`, everything else raw UTF-8); integers are written without a fraction.
pub fn canonical_json(v: &Value) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String((*k).clone()).to_string());
                out.push(':');
                write_canonical(&map[k.as_str()], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

/// One head of a multi-value register (§5.1): the value, the stamp of the change that wrote it, and that
/// change's `cid` (its dot).
#[derive(Debug, Clone, PartialEq)]
pub struct Head {
    pub value: Value,
    pub stamp: Stamp,
    pub dot: Cid,
}

impl Head {
    fn key(&self) -> (Stamp, Cid, String) {
        (self.stamp, self.dot, canonical_json(&self.value))
    }

    pub fn to_json(&self) -> Value {
        json!([self.value.clone(), self.stamp.to_string(), self.dot.to_string()])
    }

    pub fn from_json(v: &Value) -> Option<Head> {
        let a = v.as_array().filter(|a| a.len() == 3)?;
        Some(Head { value: a[0].clone(), stamp: Stamp::parse(a[1].as_str()?)?, dot: Cid::parse(a[2].as_str()?)? })
    }
}

/// A multi-value register: the writes that no other write in the set causally follows, kept in
/// `(stamp, dot, value)` order so equal sets are equal values.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Heads(Vec<Head>);

impl Heads {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Head> {
        self.0.iter()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Applies the write `w`: drops every head whose dot is in `w`'s causal past (`in_past(dot)`), then adds
    /// `w`. Under causal delivery the result is the set of maximal writes, whatever the order of concurrent
    /// writes (they never remove each other).
    pub fn apply(&mut self, w: Head, in_past: impl Fn(&Cid) -> bool) {
        self.0.retain(|h| !in_past(&h.dot));
        self.insert(w);
    }

    /// Adds a head without removing anything (snapshot join and decoding).
    pub fn insert(&mut self, h: Head) {
        let key = h.key();
        match self.0.binary_search_by(|x| x.key().cmp(&key)) {
            Ok(_) => {}
            Err(i) => self.0.insert(i, h),
        }
    }

    /// The state-based join of two registers (Almeida et al.'s `DotFun`): a head survives when both sides
    /// hold it, or when the side lacking it has not seen its dot (`covered_*` = that side's delivered set).
    pub fn join(&self, other: &Heads, covered_self: impl Fn(&Cid) -> bool, covered_other: impl Fn(&Cid) -> bool) -> Heads {
        let mut out = Heads::default();
        for h in &self.0 {
            if other.0.contains(h) || !covered_other(&h.dot) {
                out.insert(h.clone());
            }
        }
        for h in &other.0 {
            if self.0.contains(h) || !covered_self(&h.dot) {
                out.insert(h.clone());
            }
        }
        out
    }

    /// The `lww` / `once` reading: `LwwValue::merge` over the heads. `None` when nothing wrote the register.
    /// RP7 (repeats, rules 5 of the to-do schema): the heads left when the generating writes of a row (`gdots`, the dots of its
    /// `repeat_of` heads) lose to the other heads. None when nothing is dropped: no head or every head is
    /// generating (then the register resolves as it always did).
    pub fn weakened(&self, gdots: &BTreeSet<Cid>) -> Option<Heads> {
        if gdots.is_empty() {
            return None;
        }
        let strong: Vec<Head> = self.0.iter().filter(|h| !gdots.contains(&h.dot)).cloned().collect();
        (!strong.is_empty() && strong.len() < self.0.len()).then_some(Heads(strong))
    }

    pub fn resolve_lww(&self) -> Option<&Head> {
        let mut best: Option<&Head> = None;
        for h in &self.0 {
            best = Some(match best {
                None => h,
                Some(b) => {
                    let take = match h.stamp.cmp(&b.stamp) {
                        Ordering::Greater => true,
                        Ordering::Less => false,
                        Ordering::Equal => canonical_json(&h.value) > canonical_json(&b.value),
                    };
                    if take { h } else { b }
                }
            });
        }
        best
    }

    /// The `max` reading: the greatest string value (byte order) among the heads; values that are not
    /// strings compare by their canonical JSON text. Rules 5 of the to-do schema: a null head is the least value,
    /// so a null written concurrently with a date (an import from before the first generation of a repeat) never
    /// wins over it; by its text, `null` would sort above every `20xx-...` (no local write puts null in a `max`
    /// register: `updated_at` is always an instant, `repeat_through` is never written null).
    pub fn resolve_max(&self) -> Option<&Head> {
        let text = |h: &Head| (!h.value.is_null(), h.value.as_str().map(str::to_string).unwrap_or_else(|| canonical_json(&h.value)));
        self.0.iter().fold(None, |best: Option<&Head>, h| match best {
            None => Some(h),
            Some(b) => {
                let (th, tb) = (text(h), text(b));
                // Equal texts are the same reading; the head key only keeps the choice deterministic.
                if th > tb || (th == tb && h.key() > b.key()) { Some(h) } else { Some(b) }
            }
        })
    }

    pub fn to_json(&self) -> Value {
        Value::Array(self.0.iter().map(Head::to_json).collect())
    }

    pub fn from_json(v: &Value) -> Option<Heads> {
        let mut out = Heads::default();
        for h in v.as_array()? {
            out.insert(Head::from_json(h)?);
        }
        Some(out)
    }
}

/// One text version (§5.3): written by the text op of the change with stamp `stamp` and dot `dot`, on top of
/// the versions `parents` (the op's `base`). Versions are never removed (GC is a later slice).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextVersion {
    pub stamp: Stamp,
    pub text: String,
    pub parents: BTreeSet<Stamp>,
    /// The writing change: needed to tell whether a version on a converted task
    /// is concurrent with its purge (SY71) and kept in the canonical state so snapshots carry it.
    pub dot: Cid,
}

impl TextVersion {
    pub fn to_json(&self) -> Value {
        json!([
            self.stamp.to_string(),
            self.parents.iter().map(|p| Value::String(p.to_string())).collect::<Vec<_>>(),
            self.text,
            self.dot.to_string()
        ])
    }

    pub fn from_json(v: &Value) -> Option<TextVersion> {
        let a = v.as_array().filter(|a| a.len() == 4)?;
        let mut parents = BTreeSet::new();
        for p in a[1].as_array()? {
            parents.insert(Stamp::parse(p.as_str()?)?);
        }
        Some(TextVersion { stamp: Stamp::parse(a[0].as_str()?)?, parents, text: a[2].as_str()?.to_string(), dot: Cid::parse(a[3].as_str()?)? })
    }
}

/// A text write in an op: `{text, base: [stamps]}`. `base` = the displayed versions in the author's view
/// (TX7); `[]` for a new row. The base text is never sent: the receiver has those versions (causal delivery).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextOp {
    pub text: String,
    pub base: BTreeSet<Stamp>,
}

impl TextOp {
    pub fn to_json(&self) -> Value {
        json!({ "text": self.text, "base": self.base.iter().map(|s| Value::String(s.to_string())).collect::<Vec<_>>() })
    }

    /// Exactly `{text: string, base: [stamp, ...]}`.
    pub fn from_json(v: &Value) -> Option<TextOp> {
        let o = v.as_object().filter(|o| o.len() == 2)?;
        let text = o.get("text")?.as_str()?.to_string();
        let mut base = BTreeSet::new();
        for s in o.get("base")?.as_array()? {
            base.insert(Stamp::parse(s.as_str()?)?);
        }
        Some(TextOp { text, base })
    }
}

/// Key of a relation register (`rel` op); its value is `{position}` when attached, null when detached.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RelationKey<S: Schema> {
    pub relation: S::Relation,
    pub owner: String,
    pub tag: String,
}

/// Key of a position register (`pos` op); its value is a fractional key, null when removed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PositionKey<S: Schema> {
    pub list_id: String,
    pub entity_type: S::Entity,
    pub entity_id: String,
}

/// One purge of a row (§7.8): the stamp and dot of the purging change and the conversion successor, if any.
/// The tombstone set of an id is grow-only; the row is gone as soon as one purge is delivered (SY62).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Tombstone<S: Schema> {
    pub t: S::Entity,
    pub id: String,
    pub stamp: Stamp,
    pub dot: Cid,
    pub successor: Option<(S::Entity, String)>,
}

impl<S: Schema> Tombstone<S> {
    pub fn successor_json(&self) -> Value {
        match &self.successor {
            None => Value::Null,
            Some((t, id)) => json!({ "t": t.as_str(), "id": id }),
        }
    }

    /// SY63: among the purges of one id, the one with the greatest stamp names the effective successor;
    /// equal stamps compare by the canonical JSON of the successor (`null` sorts first), then by dot.
    pub fn effective<'a>(purges: impl IntoIterator<Item = &'a Tombstone<S>>) -> Option<&'a Tombstone<S>> {
        purges.into_iter().max_by(|a, b| {
            a.stamp
                .cmp(&b.stamp)
                .then_with(|| canonical_json(&a.successor_json()).cmp(&canonical_json(&b.successor_json())))
                .then_with(|| a.dot.cmp(&b.dot))
        })
    }
}
