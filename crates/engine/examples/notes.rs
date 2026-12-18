//! A schema in eighty lines: notes with a title (last writer wins) and a body (a version graph merged with diff3).
//! Two devices edit the same note while apart, exchange their changes in opposite orders, and show the same result.
//!
//!     cargo run -p stow-engine --example notes

use std::collections::BTreeMap;

use serde_json::json;
use stow_engine::causal::Past;
use stow_engine::change::{Op, SetValue};
use stow_engine::hlc::DeviceId;
use stow_engine::register::TextOp;
use stow_engine::replica::Replica;
use stow_engine::schema::{Kind, Schema, Slot, TextMerge};
use stow_engine::state::State;
use stow_engine::text::{Graph, Merger, Node};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Entity {
    Note,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Text {
    Body,
}

/// This schema has no relations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Relation {}

impl Kind for Entity {
    fn as_str(self) -> &'static str {
        "note"
    }

    fn parse(s: &str) -> Option<Entity> {
        (s == "note").then_some(Entity::Note)
    }
}

impl Kind for Text {
    fn as_str(self) -> &'static str {
        "body"
    }

    fn parse(s: &str) -> Option<Text> {
        (s == "body").then_some(Text::Body)
    }
}

impl Kind for Relation {
    fn as_str(self) -> &'static str {
        match self {}
    }

    fn parse(_: &str) -> Option<Relation> {
        None
    }
}

/// What the application shows for one note. `body` is `Err` with every side when the heads do not merge.
#[derive(Debug, PartialEq)]
struct Note {
    title: String,
    body: Result<String, Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
struct Notes;

impl Schema for Notes {
    type Entity = Entity;
    type Text = Text;
    type Relation = Relation;
    type Projection = BTreeMap<String, Note>;
    type Context<'a> = ();

    const RULES: u64 = 1;

    fn slot(_: Entity, name: &str) -> Option<Slot> {
        match name {
            "title" => Some(Slot::Plain),
            "body" => Some(Slot::Text),
            _ => None,
        }
    }

    fn project(state: &State<Notes>, _past: &dyn Past, _ctx: ()) -> BTreeMap<String, Note> {
        let mut out = BTreeMap::new();
        for ((kind, id), row) in &state.rows {
            if state.is_dead(*kind, id) {
                continue;
            }
            // A plain register: the heads are the writes nothing else causally follows; the greatest stamp reads.
            let title = row.regs.get("title").and_then(|h| h.resolve_lww()).and_then(|h| h.value.as_str()).unwrap_or("").to_string();
            // A text register: build the version graph (a version's set is ordered, so every replica builds the
            // same nodes), take its heads and merge them.
            let versions: Vec<_> = row.text.get("body").map(|v| v.iter().collect()).unwrap_or_default();
            let index = |stamp| versions.iter().position(|v| v.stamp == stamp);
            let graph = Graph::new(versions.iter().map(|v| Node { stamp: v.stamp, text: v.text.clone(), parents: v.parents.iter().filter_map(|p| index(*p)).collect() }).collect());
            let heads = graph.heads(0..versions.len());
            let body = match heads.as_slice() {
                [] => Ok(String::new()),
                heads => Merger::new(&graph, TextMerge::Diff3).merged(heads).ok_or_else(|| heads.iter().map(|h| versions[*h].text.clone()).collect()),
            };
            out.insert(id.clone(), Note { title, body });
        }
        out
    }
}

fn set(id: &str, name: &str, value: SetValue) -> Op<Notes> {
    Op::Set { t: Entity::Note, id: id.into(), v: BTreeMap::from([(name.to_string(), value)]) }
}

fn main() {
    let mut a = Replica::<Notes>::new(DeviceId::new(1).unwrap());
    let mut b = Replica::<Notes>::new(DeviceId::new(2).unwrap());

    // A writes a note; B receives it. Physical time (ms) is passed in: the engine reads no clock.
    let first = a
        .author(
            vec![
                Op::Hello,
                set("n1", "title", SetValue::Plain(json!("Groceries"))),
                set("n1", "body", SetValue::Text(TextOp { text: "milk\neggs\nbread\n".into(), base: Default::default() })),
            ],
            1_000,
        )
        .unwrap();
    b.receive([first.clone()], 1_000);

    // Apart, both edit the body on top of the version they see, and both rename the note.
    let base = [first.hlc].into();
    let from_a = a
        .author(vec![set("n1", "title", SetValue::Plain(json!("Shopping"))), set("n1", "body", SetValue::Text(TextOp { text: "oat milk\neggs\nbread\n".into(), base }))], 2_000)
        .unwrap();
    let base = [first.hlc].into();
    let from_b = b
        .author(
            vec![Op::Hello, set("n1", "title", SetValue::Plain(json!("Saturday"))), set("n1", "body", SetValue::Text(TextOp { text: "milk\neggs\nbread\ncoffee\n".into(), base }))],
            3_000,
        )
        .unwrap();

    // A third device receives everything in the opposite order and still agrees.
    let mut c = Replica::<Notes>::new(DeviceId::new(3).unwrap());
    c.receive([from_b.clone(), from_a.clone(), first], 4_000);
    a.receive([from_b], 4_000);
    b.receive([from_a], 4_000);

    let shown = a.projection(());
    println!("{shown:#?}");
    assert_eq!(shown["n1"], Note { title: "Saturday".into(), body: Ok("oat milk\neggs\nbread\ncoffee\n".into()) });
    assert_eq!(b.projection(()), shown);
    assert_eq!(c.projection(()), shown);
    // The canonical state is what replicas compare byte for byte.
    assert_eq!(a.canonical_state(), b.canonical_state());
    assert_eq!(a.canonical_state(), c.canonical_state());
}
