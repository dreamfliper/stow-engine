//! The to-do schema of Stow, a task manager in the manner of Things, on the `stow-engine` merge engine
//! (`docs/spec.md`): every device is a full replica, and what a device shows is
//! a pure function of the set of changes it delivered, whatever their arrival order, batching or transport.
//!
//! - `schema`: `Todo`, the `Schema` the engine is instantiated with.
//! - `register`: the register catalogue of every entity (§5.2), conflict marks.
//! - `project`: the read-time projection of §7 (winner group and losing branches, copies, marks, trash and purge,
//!   repairs, rollover, ordering).
//! - `derived_id`: the ids every device derives identically (copies, their checklist items, repeats).
//!
//! Rule ids in comments (`SY1`, `SP20`, `TX4`, `GC-1`) are those of `docs/spec.md`. The rules of repeating tasks
//! (cited as "repeats": `RP4` in `derived_id`, `RP7` in `project`) belong to a document that is not in this
//! repository; `RP1`-`RP5` elsewhere are the repairs of §7.9.
//!
//! The other modules are the engine's, under the engine's names, with its generic types fixed to `Todo`
//! (`change::Op` is `stow_engine::change::Op<Todo>`), so code written against this schema names no parameter.

pub mod derived_id;
pub mod project;
pub mod register;
pub mod schema;

pub use schema::Todo;
pub use stow_engine::schema::{Kind, Schema, Slot, TextMerge};
pub use stow_engine::{causal, diff3, frac, hlc, instant, lan, order, text};

pub mod change {
    pub use stow_engine::change::*;

    use crate::Todo;

    /// The merge-rules version this engine implements and writes (SY80). Rules 2 added SP30 (a projection rule), rules 3
    /// `checkpoint`'s explicit cuts (GC-1), rules 4 TX1's shared-stamp parents (a projection rule, §7.14), rules 5
    /// RP7 of repeats (a generated copy's writes lose to concurrent ordinary ones) and a null head read as the least
    /// value of a `max` register (both projection rules). Every body is written with it: a device on an older rules
    /// version would project a set holding such a body differently, so it must hold it (as rules 2 did for SP30).
    pub const RULES: u64 = 5;

    pub type Op = stow_engine::change::Op<Todo>;
    pub type Body = stow_engine::change::Body<Todo>;
    pub type Keys = stow_engine::change::Keys<Todo>;
    pub type Cut = stow_engine::change::Cut<Todo>;
}

pub mod state {
    pub use stow_engine::state::*;

    use crate::Todo;

    pub type State = stow_engine::state::State<Todo>;
    pub type EntityKey = stow_engine::state::EntityKey<Todo>;
}

pub mod snapshot {
    pub use stow_engine::snapshot::*;

    pub type Snapshot = stow_engine::snapshot::Snapshot<crate::Todo>;
}

pub mod replica {
    pub use stow_engine::replica::*;

    use crate::Todo;

    pub type Replica<L = MemLog> = stow_engine::replica::Replica<Todo, L>;
    pub type Call = stow_engine::replica::Call<Todo>;
    pub type Recorded = stow_engine::replica::Recorded<Todo>;
}

pub mod gc_page {
    pub use stow_engine::gc_page::*;

    pub type CutsPage = stow_engine::gc_page::CutsPage<crate::Todo>;
}

pub mod transport {
    pub use stow_engine::transport::*;
}

pub mod batch {
    pub use stow_engine::batch::*;

    use std::collections::BTreeSet;

    use crate::causal::Past;
    use crate::change::Cid;
    use crate::hlc::Stamp;
    use crate::register::{EntityType, TextField, TextVersion};
    use crate::state::State;

    /// A test helper for SP30's properties: was `root` the root of a losing branch of the task `original`'s own `field`
    /// versions in the causal past of the change `purge` (what the purging device showed)? `None` when the naive model
    /// does not apply: the task has no row, or continues another task (`split_from`, a copy of a copy).
    pub fn naive_branch_root_at(state: &State, index: &dyn Past, original: &str, field: TextField, root: Stamp, purge: &Cid) -> Option<bool> {
        let row = state.rows.get(&(EntityType::Task, original.to_string()))?;
        if row.regs.contains_key("split_from") {
            return None;
        }
        let vs: Vec<&TextVersion> = row.text.get(field.as_str()).map(|v| v.iter().collect()).unwrap_or_default();
        let versions: Vec<NaiveVersion> = vs.iter().map(|v| NaiveVersion { stamp: v.stamp, text: v.text.clone(), parents: v.parents.clone(), level: 0 }).collect();
        let before: BTreeSet<usize> = (0..vs.len()).filter(|i| index.in_past(&vs[*i].dot, purge)).collect();
        Some(naive_partition_of(&versions, &before, field).is_some_and(|p| p.roots.contains(&root)))
    }
}
