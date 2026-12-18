//! The seam between the engine and an application: a `Schema` names the entity kinds, the text fields and the
//! relations of an application, says how each register of a row is stored, and reads the merged state.
//!
//! The engine is generic over one `Schema` type. It never looks inside a plain value and never decides what a row
//! shows: it delivers changes causally, keeps every register's concurrent heads and every text field's version
//! graph, and joins states. What a concurrent pair of heads reads as, what happens to the losing side of a text
//! conflict, which rows a deletion hides: those are the schema's `project`.
//!
//! The order of a kind's values is part of the format: rows of the canonical state and the cuts of a checkpoint
//! are sorted by it, and a checkpoint's cuts are inside a change's content id. So a kind is ordered as declared
//! (`#[derive(PartialOrd, Ord)]` on an enum), new values are added at the end, and names are only how a value is
//! written in JSON.

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::hash::Hash;

use super::causal::Past;
use super::state::{EntityKey, Row, State};

/// A closed set of names: entity kinds, text fields or relations.
pub trait Kind: Copy + Ord + Hash + Debug + 'static {
    /// The name in JSON (ops, the canonical state, snapshots).
    fn as_str(self) -> &'static str;
    fn parse(s: &str) -> Option<Self>;
}

/// How a register of a row is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// Concurrent heads with their dots; a write removes the heads in its causal past.
    Plain,
    /// A version graph: every write is a version on top of the versions its author displayed.
    Text,
    /// Computed when the state is read; a change that writes it is malformed.
    Derived,
}

/// How two heads of a text field merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextMerge {
    /// Only equal texts merge (a one-line field: a title).
    Equal,
    /// A line-based three-way merge over the merge base (a multi-line field: notes).
    Diff3,
}

pub trait Schema: Copy + Ord + Hash + Debug + Default + 'static {
    type Entity: Kind;
    /// The text fields. A register stored as `Slot::Text` is named after one of them.
    type Text: Kind;
    type Relation: Kind;
    /// What `project` gives: the rows as the application reads them.
    type Projection;
    /// What `project` needs besides the state (the device's local day, for one).
    type Context<'a>;

    /// The merge-rules version written into every body. A replica holds, and does not deliver, a body written
    /// under a greater one: a change in how a set of changes reads (in the engine or in `project`) takes a new
    /// version, so two devices never show different results for one delivered set.
    const RULES: u64;

    /// The slot of register `name` on `t`; `None` for a register this version does not know. Such a register is
    /// kept, with its heads, apart from the known ones, and forwarded.
    fn slot(t: Self::Entity, name: &str) -> Option<Slot>;

    /// Whether a checkpoint may cut text field `field` of an entity of kind `t`.
    fn cut_allowed(_t: Self::Entity, _field: Self::Text) -> bool {
        true
    }

    /// Adds to `pinned` the rows whose text history must stay whole because `row` reads it: a checkpoint cuts
    /// neither `row`'s registers nor theirs. Purged rows and their successors are always pinned.
    fn pin(_key: &EntityKey<Self>, _row: &Row, _pinned: &mut BTreeSet<EntityKey<Self>>) {}

    /// The read-time function from the merged state to what the application shows. Pure: it depends on the state
    /// and `ctx` only, so it cannot depend on the order in which changes arrived.
    fn project(state: &State<Self>, past: &dyn Past, ctx: Self::Context<'_>) -> Self::Projection;
}
