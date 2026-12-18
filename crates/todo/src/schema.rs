//! `Todo`: the schema the engine is instantiated with.

use std::collections::BTreeSet;

use stow_engine::causal::Past;
use stow_engine::schema::{Kind, Schema, Slot, TextMerge};
use stow_engine::state::Row;

use crate::change::RULES;
use crate::project::{Projection, project};
use crate::register::{EntityType, RegisterKind, Relation, TextField, register};
use crate::state::{EntityKey, State};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Todo;

impl Kind for EntityType {
    fn as_str(self) -> &'static str {
        EntityType::as_str(self)
    }

    fn parse(s: &str) -> Option<EntityType> {
        EntityType::parse(s)
    }
}

impl Kind for TextField {
    fn as_str(self) -> &'static str {
        TextField::as_str(self)
    }

    fn parse(s: &str) -> Option<TextField> {
        TextField::parse(s)
    }
}

impl Kind for Relation {
    fn as_str(self) -> &'static str {
        Relation::as_str(self)
    }

    fn parse(s: &str) -> Option<Relation> {
        Relation::parse(s)
    }
}

/// A title merges only with an equal title; notes merge by diff3 (§7.4).
impl From<TextField> for TextMerge {
    fn from(f: TextField) -> TextMerge {
        match f {
            TextField::Title => TextMerge::Equal,
            TextField::Notes => TextMerge::Diff3,
        }
    }
}

impl Schema for Todo {
    type Entity = EntityType;
    type Text = TextField;
    type Relation = Relation;
    type Projection = Projection;
    /// The device's local day (rollover, §7.11); `None` projects without it.
    type Context<'a> = Option<&'a str>;

    const RULES: u64 = RULES;

    fn slot(t: EntityType, name: &str) -> Option<Slot> {
        Some(match register(t, name)?.kind {
            RegisterKind::Marks => Slot::Derived,
            k if k.is_text() => Slot::Text,
            _ => Slot::Plain,
        })
    }

    /// Only a task's title is a version graph; a project's is `lww`.
    fn cut_allowed(t: EntityType, field: TextField) -> bool {
        !(field == TextField::Title && t != EntityType::Task)
    }

    /// TX1's lineage: a copy (`split_from`) reads the text of the task it split from, so neither is cut.
    fn pin(key: &EntityKey, row: &Row, pinned: &mut BTreeSet<EntityKey>) {
        if let Some(h) = row.regs.get("split_from")
            && h.iter().any(|x| !x.value.is_null())
        {
            pinned.insert(key.clone());
            pinned.extend(h.iter().filter_map(|x| x.value.as_str().map(|v| (EntityType::Task, v.to_string()))));
        }
    }

    fn project(state: &State, past: &dyn Past, local_day: Option<&str>) -> Projection {
        project(state, past, local_day)
    }
}
