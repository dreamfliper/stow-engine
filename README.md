# stow-engine

[Stow](https://stow.stow-relay-do.workers.dev/) is a local-first task manager built on this Rust merge engine.
You can edit a task on your phone and its checklist on your laptop while both are offline. When the devices
sync, each merges the changes locally. The optional relay passes changes between devices.

[See Stow on desktop and mobile](https://stow.stow-relay-do.workers.dev/#planner)

Every device holds a full replica and works without a server. What a device shows is a pure function of the
set of changes it has delivered. Arrival order, batching and transport do not change it.

This repository holds the engine, the schema Stow runs on it, and an optional relay that devices can sync
through. The app and its SQLite store are not here.

| Crate | What it is |
|---|---|
| `crates/engine` (`stow-engine`) | The engine, generic over a `Schema`. Pure and in memory: no I/O, no threads, no clock read. Depends on `serde_json` and `sha2`. |
| `crates/todo` (`stow-todo`) | Stow's to-do schema: the registers of tasks, projects, areas, tags and checklist items, and the projection that reads the merged state. It is the schema the conformance vectors are written in. |
| `crates/relay` (`stow-relay`) | An optional store-and-forward relay: HTTP and a WebSocket on SQLite. It checks a change's envelope and never reads its body. Replicas work without it. |
| `crates/relay-conformance` | A black-box suite over a relay's base URL. It does not depend on `stow-relay`, so it can judge any relay. |

## What the engine does

- **Changes.** A device seals its writes into a change: an envelope (device, sequence number, the previous
  change of that device, causal dependencies, a hybrid-logical-clock stamp) and a body of ops. The change's id is
  a hash of its content.
- **Causal delivery.** A replica delivers a change only after everything it depends on. Changes that arrive
  early are held; duplicates are dropped; a device restored from a backup (two changes with one sequence number)
  is detected as a fork without a server.
- **Registers with dots.** A register keeps the writes that no other write causally follows. A write removes
  only the heads in its own causal past, so concurrent writes both stay and the reader resolves them (last writer
  wins, or the greatest value). A stamp from a clock that ran ahead cannot beat a write that causally follows it.
- **Text as a version graph.** Every write of a text field is a version on top of the versions its author was
  shown. Heads merge by a line-based three-way merge over their merge base, in a fixed order.
- **Snapshots and joins.** A replica can send its state with the causal headers it covers; the receiver joins it
  with its own state (a state-based join), so a device that was away does not need every change.
- **Garbage collection without a server.** Once every member has delivered a version, a checkpoint may cut the
  text history below it, and held change bodies may be pruned. Both scans run in pages.
- **Order keys.** Fractional keys for list order, and the choice of which items of a reordered list keep their key.

## Why build another merge engine?

We wanted to control what happens **after** a conflict. Existing CRDT libraries could provide the building
blocks. The question we needed to answer for Stow was which task should receive the next edit.

Imagine a phone and a laptop change the same line of a task’s notes while offline. A tablet receives both
edits. In this example, the edits conflict and [Stow’s task schema](crates/todo/src/project.rs) shows the laptop’s version on the
original task and the phone’s version as a separate, editable task beside it.

The phone still sees one task. You keep typing on it. When those edits reach the tablet, they belong to
the copy, even though the phone sent them under the original task ID.

We built the engine to track which text versions each edit was based on. The schema uses that history to
route later edits and derive a stable ID for the copy from the original task ID and the first divergent
edit on its branch. Every device can do this independently, without asking a server to order the edits.

The [three-device test case](conformance/sync/sp10-redirect-unaware-device-continues.json) shows how
the copy keeps its ID across successive edits and how all three devices converge.

## Prior art

[Automerge](https://docs.rs/automerge/latest/automerge/) is a close reference point. Suppose two devices
rename the same task while offline. If the title is a string in an Automerge map, a normal read returns one
value and `ReadDoc::get_all()` exposes both concurrent values. In Stow, the to-do schema turns the two
titles into linked tasks. The user can inspect either version and keep one or both.

For collaborative editing, Automerge also has a text type. Other Rust libraries include
[Yrs](https://docs.rs/yrs/latest/yrs/), a Yjs-compatible implementation with shared rich text, and
[Loro](https://docs.rs/loro/latest/loro/), which supports rich text and movable lists.

Stow records each save of a notes field as a whole text version with links to the versions the editor saw.
The [version graph](crates/engine/src/text.rs) supplies the common base for a line-by-line three-way merge.
Two devices can edit different lines and get a single note back. Incompatible edits to the same line can
produce a second task.

[diffy](https://docs.rs/diffy/latest/diffy/) offers three-way text merging in Rust. Stow has its
[own implementation](crates/engine/src/diff3.rs) so every replica uses the same tie-breaking rules when
matching repeated lines. Its treatment of overlapping edits follows section 3 of Khanna, Kunal and Pierce’s
[*A Formal Investigation of Diff3*](https://www.cis.upenn.edu/~bcpierce/papers/diff3-short.pdf).

## A schema

A schema names the entity kinds, the text fields and the relations, says how each register is stored, and reads
the state. `crates/engine/examples/notes.rs` is a complete one in about eighty lines:

```sh
cargo run -p stow-engine --example notes
```

Two devices edit one note while apart, a third receives the changes in the opposite order, and all three show the
same merged text.

## Tests

```sh
cargo test
```

- Unit tests of each module.
- `conformance/`: vectors that any implementation of the engine and the to-do schema must pass, as JSON:
  pure functions (clock, fractional keys, diff3, derived ids, the text graph) and merge vectors (replicas, steps
  over three simulated transports, the expected projection and canonical state). `conformance/README.md` has the
  format; the Rust runner is `crates/todo/tests/conformance.rs`.
- `crates/relay/tests` runs the relay over real HTTP on 127.0.0.1, and `crates/relay-conformance` runs its
  black-box suite against the relay's binary (it builds it first). Both listen only on loopback.
- `batch` in the engine is a second, from-scratch computation of the state and of the text partition that shares
  no code with the incremental path. Stow's property tests compare the two on random histories; those tests need
  Stow's store and are not in this repository.

`docs/spec.md` is the design: the rules the code comments cite by id (`SY1`, `SP20`, `TX4`, `GC-1`).

## Status

Stow runs on this code. The API is not stable and the crates are not on crates.io; depend on a git revision.

Parts of the engine still carry the shape of the schema it was written for. The `clear` op and
`State::cleared` are a set of dismissed conflict marks keyed by task id, and a relation key names its two ends
`owner` and `tag`. They are part of the wire format, so they stay; another schema can ignore the first and
read the second as any pair of ids.

## Licence

MIT or Apache-2.0, at your option.
