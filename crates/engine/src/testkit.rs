//! A small schema for the engine's own unit tests: a to-do list with tasks, projects and tags. A task's title is
//! a text field that merges only when equal, notes merge by diff3, and `conflicts` is derived.

use super::causal::Past;
use super::schema::{Kind, Schema, Slot, TextMerge};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EntityType {
    Task,
    Project,
    Tag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TextField {
    Title,
    Notes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Relation {
    TaskTags,
}

macro_rules! kind {
    ($t:ident { $($v:ident => $s:literal),+ }) => {
        impl Kind for $t {
            fn as_str(self) -> &'static str {
                match self {
                    $($t::$v => $s),+
                }
            }

            fn parse(s: &str) -> Option<$t> {
                match s {
                    $($s => Some($t::$v),)+
                    _ => None,
                }
            }
        }
    };
}

kind!(EntityType { Task => "task", Project => "project", Tag => "tag" });
kind!(TextField { Title => "title", Notes => "notes" });
kind!(Relation { TaskTags => "task_tags" });

impl From<TextField> for TextMerge {
    fn from(f: TextField) -> TextMerge {
        match f {
            TextField::Title => TextMerge::Equal,
            TextField::Notes => TextMerge::Diff3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Demo;

impl Schema for Demo {
    type Entity = EntityType;
    type Text = TextField;
    type Relation = Relation;
    type Projection = ();
    type Context<'a> = ();

    const RULES: u64 = 5;

    fn slot(t: EntityType, name: &str) -> Option<Slot> {
        match (t, name) {
            (EntityType::Task, "title") | (EntityType::Task | EntityType::Project, "notes") => Some(Slot::Text),
            (EntityType::Task, "conflicts") => Some(Slot::Derived),
            (_, "title" | "due_at" | "deleted_at" | "created_at" | "updated_at") => Some(Slot::Plain),
            _ => None,
        }
    }

    fn cut_allowed(t: EntityType, field: TextField) -> bool {
        !(field == TextField::Title && t != EntityType::Task)
    }

    fn project(_state: &crate::state::State<Demo>, _past: &dyn Past, _ctx: ()) {}
}

pub const RULES: u64 = <Demo as Schema>::RULES;

pub type Op = crate::change::Op<Demo>;
pub type Body = crate::change::Body<Demo>;
pub type Keys = crate::change::Keys<Demo>;
pub type State = crate::state::State<Demo>;
pub type EntityKey = crate::state::EntityKey<Demo>;
pub type Replica = crate::replica::Replica<Demo>;
