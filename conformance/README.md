# Conformance vectors

Shared test vectors for the merge engine (`crates/engine`) with the to-do schema (`crates/todo`), as specified in
`docs/spec.md`: the pure functions of its §19.1 and the merge vectors of its §19.2. Any implementation of the engine
runs the same files and must pass all of them. The Rust runner is `crates/todo/tests/conformance.rs`
(`cargo test -p stow-todo --test conformance`).

- `pure/<name>.json`: 6 files, 65 cases of pure functions (`{fn, input, expect}`).
- `sync/<name>.json`: 49 merge vectors (replicas, steps, final state).
- `frac-rocicorp-4.0.0.json`: every call and result of the npm library `fractional-indexing` 4.0.0 (CC0) on its own
  test inputs, on seeded random insertion walks and on a set of `generateNKeysBetween` calls, produced by running the
  library itself. `crates/todo/tests/frac.rs` checks the fractional-key port against it; the one difference is that the
  port refuses a reversed pair `(a, b)` with `a > b`, which the library swaps.
- `tools/`: the scripts that wrote `pure/` and `sync/` (below, "Generators").

## Generators

- `tools/gen_pure.py <dir>` writes `pure/*.json` into `<dir>`; `tools/gen_sync.py <dir>` writes the merge vectors it
  knows into `<dir>` (run them from this folder as `python3 tools/gen_pure.py pure` and `python3 tools/gen_sync.py sync`).
- Every expectation in them is written by hand, with the reasoning next to it, except the hashes, `cid`s, base64 bodies
  and derived ids in `pure/ids.json`, which `gen_pure.py` computes with Python's `hashlib` and `base64` (independently
  of the Rust code), and `final.state` of each merge vector.
- `final.state` is left out by `gen_sync.py` and filled by the Rust runner: `STOW_SYNC_REGEN=1` rewrites the
  `final.state` of every converged merge vector with the state the engine reached, `STOW_SYNC_REGEN=<vector name>` that
  vector's only. It is written once, after every hand-written step and projection expectation of the vector has
  passed; later runs compare against it. `gen_sync.py` keeps the `final.state` already in a file, so rerunning it does
  not lose it.
- `gen_sync.py` does not produce `gc04`, `gc05`, `gc06` and `sy26`: those four were written by hand, and their
  `final.state` filled with `STOW_SYNC_REGEN=<name>`.
- The projection expectations are never regenerated.

## The runner contract

1. A runner for `pure/`: the functions of the table below.
2. A runner for `sync/`: an in-memory engine per replica, the step kinds below, and the three simulated transports
   (direct, relay, folder).
3. The run fails when a file is missing or unexpected (the runner keeps a manifest of both folders), when a step,
   function, input key or envelope key is unknown, when a replica's `clock` or `ids` list has a value left over or is
   asked for one more value than it has, and when any expectation differs. A runner that skips what it does not
   understand proves nothing. `STOW_SYNC_VECTOR_DIR` points the Rust runner at a copy of this folder, for checking
   it against tampered vectors.

## Byte-level contract

- **Canonical JSON** (used for `cid`, bodies, LWW ties and state comparison): object keys sorted by their UTF-8 bytes at
  every level, no whitespace, integers without a fraction, strings escaped as `serde_json` does: `\"`, `\\`, `\n`, `\r`,
  `\t`, `\b`, `\f`, every other control character as `\u00xx` (lowercase hex), everything else raw UTF-8.
- **Body bytes** written by an author: the canonical JSON of `{rules, ops}`, then standard base64 with padding
  (RFC 4648 §4). A receiver hashes the base64 text it was given and never re-encodes.
- **`cid`**: lowercase hex of the first 16 bytes of SHA-256 over the canonical JSON of
  `{v, device, dseq, prev, deps, hlc, enc, body}` (`body` = the base64 text). `pure/ids.json` pins three envelopes.
- **Stamps** `LLLLLLLLLLLL-CCCC-DDDDDDDDDDDDDDDD` (lowercase hex) compare as byte strings (SY20).
- **Derived ids**: `split_copy_id(original, root stamp)` = `uuid8(sha256("stow/split/v1\n<original>\n<stamp>"))`,
  `split_item_id(copy, item)` = `uuid8(sha256("stow/split-item/v1\n<copy>\n<item>"))` (`crates/todo/src/derived_id.rs`).

## Pure functions

| `fn` | input | expect |
|---|---|---|
| `hlcLocal` | `{hlc: {l, c}, pt, device}`; `pt` an instant or ms | `{stamp, hlc}` or `{error: "CLOCK_EXHAUSTED"}` |
| `hlcReceive` | `{hlc, m: stamp, pt}` | `{hlc}` or `{error: "CLOCK_EXHAUSTED"}` |
| `hlcCompare` | `{a, b}` | `-1`, `0` or `1` |
| `fracBetween` | `{a, b}` (null = open end) | key, or `{error: true}` |
| `fracNBetween` | `{a, b, n}` | keys, or `{error: true}` |
| `reorderKeep` | `{keys}` (null = no key) | per item: null = keep, else the new key (FK-3) |
| `diff3Merge` | `{base, a, b}` | `{clean: text}` or `{conflict: true}`; the runner also merges with `a`, `b` swapped and requires the same result |
| `cid` | the envelope without `cid`, `body` as a JSON object | `{cid, body}` (`body` = the base64) |
| `splitId`, `splitItemId` | `{original, version}`, `{copy, item}` | the id |
| `textMerged` | `{field, versions, set}` | `{clean: text}` or `{conflict: true}` (TX5/TX6) |
| `textBase` | `{versions, x, y}` | `{mca: [stamps], base}` (TX3/TX4, field notes) |
| `textPartition` | `{field, versions, heads}` | `{order, winners, shown, branches: [{root, heads, versions}]}` (SP2-SP5) |

`versions` = `[[stamp, [parent stamps], text], ...]`; a parent stamp names every version with that stamp (forks). Result
lists hold stamps in node order (stamp, then text bytes).

## Merge vector shape

```jsonc
{
  "name": "sp01-title-split",              // equals the file name
  "rules": ["SP1", "SP20"],                // spec rule ids the vector exercises
  "description": "...",
  "replicas": {                            // device: 16 hex digits, or null for a replica made by a clone step
    "A": { "device": "aaaaaaaaaaaaaaaa", "clock": ["2026-11-15T10:00:01.000Z", "..."], "ids": [] }
  },
  "steps": [ ... ],
  "final": { "converged": true, "local_day": null, "projection": { ... }, "state": { ... } }
}
```

There is no `initial` (`docs/spec.md` §19.2 shows one): every vector builds its starting data with ordinary steps, so all changes
have real stamps and `cid`s.

### Placeholders

Strings (values and object keys) in steps and expectations are substituted before use:

- `$X.n` / `#X.n`: the stamp / `cid` of the n-th change authored by replica `X` in this vector (1-based). A replica made
  by `clone` inherits the names of the changes its source had authored, and continues counting from there. A `rotate`
  authors two changes (`hello`, `retire`).
- `$name` / `#name`: the stamp / `cid` of an envelope injected with `"name": "name"`.
- `=split(<id>,<stamp>)`: `split_copy_id(id, stamp)`; `<id>` may itself be a `=split(...)` (nested copies; the last
  comma separates the stamp). `=item(<original>,<stamp>,<item>)`: `split_item_id(=split(<original>,<stamp>), item)`.

### Steps

| Step | Meaning |
|---|---|
| `{"on": "A", "ops": [...], "rules"?: 1, "expect"?: {...}}` | A authors one sealed change with these §6.2 ops (`Hlc::local` of A's next clock value; `dseq`, `prev`, `deps` per SY30-SY35) and delivers it. `expect` is a subset of `{dseq, prev, deps, hlc, cid, status}` |
| `{"deliver": {"from"?, "to", "changes": "all" or ["A.1", ...], "order"?: "forward"/"reverse"}, "expect"?: {stored, duplicate, delivered}}` | Hands envelopes to `to`. `"all"` = what `from` holds that `to`'s summary lacks (§12.4); a list names authored or injected changes |
| `{"exchange": ["A", "B"], "via"?: "direct"/"relay"/"folder"}` | A full exchange. Relay: A, B, A each push what the relay lacks and pull what they lack. Folder: A writes, B reads, B writes, A reads. One relay and one folder per vector |
| `{"exchange_all": true}` | Direct exchanges between every pair until nothing more is delivered |
| `{"snapshot": {"from", "to"}}` | `to` joins `from`'s snapshot (§12.7) |
| `{"inject": {"to", "envelope": {...}}, "expect": {status, error?, stored?}}` | A raw envelope; `body` may be a JSON object (canonical JSON + base64 is applied) and `cid` is computed when absent. `status`: `rejected` (envelope refused, `error` = `BAD_ENVELOPE` / `CID_MISMATCH` / `TOO_LARGE`), `buffered`, `delivered`, `unsupported` (newer `v`, `enc` or `rules`, SY80), `corrupt` (bad body or `prev`/dep mismatch; `error` may be `BAD_BODY`) |
| `{"clone": {"from": "A", "as": "A2"}}` | A2 (declared with `device: null`) becomes a byte copy of A's replica: a restored or cloned file (§4.5) |
| `{"rotate": "A3"}` | SY43 with the next value of A3's `ids` as the new device id and one clock value |
| `{"checkpoint": "A", "expect": {"cuts", "absent"}}` | A computes GC-1's cuts as an author does (no threshold): `cuts` = `[[t, id, field, stamp], ...]`, `absent` = how many versions they remove. When there is at least one cut, A authors `{op: "checkpoint", cuts}` (rules 3, one clock value) |
| `{"ack": "A", "expect": true/false}` | §12.8 with no interval: whether A is due to ack; when it is, A authors an empty change (one clock value, rules 2) |
| `{"prune": "A", "expect": n}` | §12.8 with no relay and no age limit: A drops the held bodies that every member's latest delivered change covers (its own included); `n` = how many |
| `{"checkpoint_pages": "A", "rows": r, "expect": {"pages", "cuts", "absent"}}` | §12.8 paged compaction: A scans GC-1's candidate rows (a text field with two or more versions) in entity-key order, at most `r` per page, and writes nothing. `pages` = `[[rows read, cuts, absent], ...]`; `cuts` and `absent` are the pages together, which must equal what `checkpoint` would compute. The cuts are kept for `checkpoint_write` |
| `{"checkpoint_write": "A", "cuts": k}` | The next `k` cuts of A's last `checkpoint_pages`, in their order, as one `{op: "checkpoint", cuts}` (rules 3, one clock value): one chunk of a paged checkpoint |
| `{"prune_pages": "A", "bodies": b, "expect": [n, ...]}` | §12.8 paged compaction with no relay and no age limit: the prunable bodies in log-key order `(device, dseq, cid)`, at most `b` per page, each page dropped before the next is asked; `expect` = the pages' sizes. Together they are what `prune` drops |
| `{"check": "C", "local_day"?, "projection"?, "status"?, "forked"?, "delivered"?, "versions"?, "held"?}` | Expectations on C: a projection (below), the held status of named changes, the list of devices C sees forked (SY40), the number of delivered changes, the number of stored text versions per register (`{"task:t:notes": 1}`), the number of held bodies |

Clock: every `on` step and every `rotate` reads the replica's clock exactly once, and so do a `checkpoint` that finds
cuts, a `checkpoint_write` and an `ack` that is due. Deliveries, exchanges and snapshot
joins read no clock; `Hlc::receive` uses the replica's last read value (0 before the first). All `clock` and `ids`
values must be used.

### Projections

`check.projection` and `final.projection` are matched against the projection's JSON. The row collections (`tasks`,
`projects`, `sections`, `areas`, `tags`, `checklist_items`, `devices`) are objects keyed by id: the keys must be exactly
the visible ids, and each row is a subset match. Every other key is a subset match: objects need the listed keys, arrays
need the same length and match in order.

| Key | Content |
|---|---|
| `tasks[id]` | the task row's fields (`title`, `notes`, `status`, `is_inbox`, `is_someday`, `project_id`, `section_id`, `area_id`, `scheduled_at`, `due_at`, `created_at`, `updated_at`, `completed_at`, `deleted_at`) plus `split_from`, `title_versions`, `notes_versions` (displayed versions, TX7, stamp order), `conflicts: [{id, with_task_id, fields, partner_state: active/trashed/purged}]` (mark-id order), and `x` (unknown registers) when present. Repairs and rollover applied |
| `projects[id]`, `areas[id]` | their fields plus `notes_versions` (all heads) |
| `task_tags`, `project_tags`, `area_tags` | attached relations `{task_id, tag_id, position}` in (owner, tag) order |
| `positions` | `{list: [[entity type, id, key, inherited], ...]}` in (key, entity type, split path) order (SP25) |
| `members` | devices with a hello and no retire (§4.6) |
| `copies` | derived copies `{id, original, root, fields, materialized, visible}` in id order |

`final.converged: true` requires every replica's canonical state and projection to be equal; `final.state` is that
canonical state, compared byte for byte (canonical JSON). It is the only part of a vector produced by the engine
(see "Generators" above), and it pins the format for other implementations. Its shape: `{covers: [[device, dseq, cid], ...]
(delivered tips), state: {rows: [{t, id, r: {register: [[value, stamp, dot], ...]}, tx: {field: [[stamp, [parents],
text, dot], ...]}, x}], relations, positions, tombstones: [{t, id, purges: [[stamp, dot, successor]]}], cleared,
hellos, retired, checkpoints: [[cid, [[t, id, field, stamp], ...]], ...]}}`.

## Rules covered

| Vector | Steps or cases | Rules |
|---|---:|---|
| `pure/diff3` | 9 | TX5 |
| `pure/frac` | 16 | FK-1 |
| `pure/hlc` | 15 | SY20, SY21, SY22 |
| `pure/ids` | 6 | SY32, SP20, SP23 |
| `pure/reorder-keep` | 6 | FK-3 |
| `pure/text-graph` | 13 | TX1-TX6, SP2, SP3, SP5, SP6, SP8, SY42 |
| `sync/sp01-title-split` | 5 | SP1-SP5, SP20, SP22, SP40, SP44 |
| `sync/sp02-notes-clean-merge` | 8 | TX4, TX5, TX7, SP3 |
| `sync/sp03-false-conflict` | 5 | SP8, TX5 |
| `sync/sp04-overlap-split` | 5 | SP2, SP3, SP5, SP21 |
| `sync/sp05-title-and-notes-one-copy` | 5 | SP20 |
| `sync/sp06-three-heads-fold` | 7 | SP2, SP3, TX5 |
| `sync/sp07-winner-by-side-root` | 12 | SP2, SP6, SP29 |
| `sync/sp08-split-vs-delete-unaware` | 12 | SP22, SP26, SP27, Q4 |
| `sync/sp09-split-vs-purge` | 9 | SP28, SY62, SP40 |
| `sync/sp10-redirect-unaware-device-continues` | 13 | SP21, SP6, SP29 |
| `sync/sp11-nested-splits` | 10 | SP21, SP26 |
| `sync/sp12-copy-overlay-and-materialize` | 13 | SP22, SP26, SP27 |
| `sync/sp13-copy-order-in-lists` | 5 | SP25 |
| `sync/sp14-copy-checklist-tags` | 6 | SP23, SP24 |
| `sync/sp15-marks` | 11 | SP40, SP41, SP43 |
| `sync/sp16-absorb` | 10 | §7.15 case 2, SP3, SP40 |
| `sync/sp17-converted-copy-redirect` | 10 | SY70, SY71, SP21, SP26, TX1 |
| `sync/sp18-nested-copy-materialized-alone` | 15 | SP21, SP26, TX1, SP25 |
| `sync/sp19-copy-taken-out-of-a-list` | 8 | SP25, SP26 |
| `sync/sp20-purged-copy-stays-gone` | 15 | SP30, Q1, SY62, SY80, SP21 |
| `sync/sp21-shared-stamp-handed-branch` | 14 | TX1, SP21, SP26, SY25 |
| `sync/sy01-different-registers` | 6 | SY1, SY35, SY47, §7.2 |
| `sync/sy02-concurrent-same-register` | 7 | SY20, SY22, §5.1 |
| `sync/sy03-bk1-group` | 5 | BK1, §5.2, §7.2 |
| `sync/sy04-tags-add-remove` | 9 | SY52 |
| `sync/sy05-causal-lww-beats-future-stamp` | 10 | SY22, §5.1, §17, P10 |
| `sync/sy06-trash-vs-edit` | 5 | SY60, §7.2 |
| `sync/sy07-purge-wins` | 10 | SY51, SY61, SY62 |
| `sync/sy08-repairs-at-read-time` | 7 | RP1-RP4, SY51 |
| `sync/sy10-rollover-display` | 4 | SY75, RO2 |
| `sync/sy13-unknown-register` | 5 | SY48 |
| `sync/sy14-rules-99-held` | 9 | SY80, SY2, SY6 |
| `sync/sy15-conversion-retarget` | 7 | SY70, SY71, TX1, §7.6 |
| `sync/sy16-section-conversion` | 5 | SY72 |
| `sync/sy17-two-purges-successors` | 7 | SY63, SY71, TX1 |
| `sync/sy19-fork-restore` | 13 | SY40-SY43, SY45, SY46, TX1 |
| `sync/sy20-dedup-and-buffer` | 15 | SY2, SY33, SY37 |
| `sync/sy21-summary-stops-at-a-gap` | 7 | §12.4, SY2 |
| `sync/sy22-later-plain-purge-beats-a-conversion` | 7 | SY63, SY71, SY62, TX1 |
| `sync/sy23-project-notes-divider-nested` | 11 | §7.6, SP2, SP3, SP5, TX7, Q2 |
| `sync/sy24-retargeted-title-vs-a-later-rename` | 7 | SY71, Q2, §5.1 |
| `sync/sy25-snapshot-releases-the-buffer` | 8 | §12.7, SY2, §3.4 |

`sync/sy26-split-seal-part-way` (14 steps) is not a row of this table either: SY84, SY85, SY87, SY2, §12.4, SY62, SP2,
SP5, SP20. Its changes are the parts of a split seal, delivered part-way and out of order; the parts are ordinary `on`
steps.

The six `sync/gc*` vectors are not rows of this table. Their own `rules` fields: `gc01-checkpoint` GC-1, GC-2, GC-3,
§12.8, SY45; `gc02-members-and-retire` GC-1, SY45, SY46, §4.6, §12.8; `gc03-concurrent-checkpoints-snapshot-prune`
GC-2, GC-4, §12.7, §12.8, §3.4; `gc04-cut-below-a-receive-bounded-descendant` GC-1, GC-2, SY22, §7.16;
`gc05-paged-checkpoint` GC-1, GC-2, §12.8, SY45; `gc06-paged-prune` §12.8, §12.7. So GC-1 to GC-4 are each covered.

Not covered by a vector: SY10/SY11 (id drawing), SY23 (persistence), SY24 (removed), SY76/SY77 (store events), SY78/SY79
(import, reset), SP42 (which operations clear), §11 (file format). They are outside this repository: it has no store
and no id drawing.

## Choices the vectors pin (where the spec left room)

- **Lineage (TX1)**: the entity, its `split_from` chain, then every id whose purge named it as successor (not only the
  effective one). The chain follows written `split_from`s; where it reaches a copy that has no row (a copy of a copy
  materialized while its parent copy was never written, which SP26 allows), it continues with the original that id was
  derived from (`split_copy_id(original, root)`, learned when the projection derives that copy; the projection repeats
  until no chain ends at such an id). Such a materialized copy is also processed after every other task, so its parent
  copy is derived first and hands it its branch (`sp18`). A parent stamp found nowhere in the lineage is dropped. So
  converting an unwritten copy needs the copy materialized in the same change (SP26), which writes its `split_from`
  (`sp17`).
- **Shared stamps (TX1, rules 4)**: a parent stamp also names the versions with that stamp on later entities of the
  lineage that are in the context task's assigned set (the writer's task, or for a project the converted task first in
  its lineage). The projection repeats with the parents this adds until none is added (`sp21`).
- **SY71** retargets the versions *assigned* to the converted task, including a branch handed to it as a copy (`sp17`).
- **Copies of copies' overlay (SP22-SP24)**: plain registers inherit per register; checklist items and tag relations
  are inherited only while the copy has no row of its own (unmaterialized).
- **§7.6 divider**: winner group first, then each losing branch in rank order; a branch whose heads conflict among
  themselves is laid out the same way, recursively.
- **SP25 order**: `(key, entity type, split path, id)`. A task inherits a list position only where it has no position register of its own: a null there (removed
  from the list) is its own and keeps it out of the list (`sp19`).
- **Forked stamps (SY42)**: two losing branches of one field whose roots share a stamp derive the same copy id; the copy
  gets both branches.
- **SY50 defaults**: `""` for titles, notes and names; `bucket` all false/null; `life` open; section `status` open;
  instants `1970-01-01T00:00:00.000Z`; everything else null.
- **Snapshots** carry the header (`cid`, device, `dseq`, `prev`, `deps`, stamp) of every covered change, not only the
  chains' version vectors (§12.7), so a joined replica checks later `prev`/`deps` and answers SY37 exactly, forks
  included.
- **Summaries** advertise only changes whose whole `prev` chain is held (§12.4).
- **Envelopes** have exactly the nine keys; `deps` sorted and unique; `prev` null exactly for `dseq` 1; `v` other than 1,
  `enc` other than `json-v1` and `rules` above the engine's own version (`stow_todo::change::RULES`) are held, not
  delivered. Rules 2 adds SP30 (a plain purge of a copy supersedes the branch it held, §7.15 case 6); the engine applies
  it to every purge it holds, rules-1 bodies included. Rules 3 gives checkpoints their cuts. Rules 4 adds TX1's
  shared-stamp parents (a projection rule). Rules 5 makes a generated copy's writes lose to concurrent ordinary ones and
  reads a null head as the least value of a `max` register (both projection rules). The engine writes its own rules
  version on every body it authors, so a change the engine authors itself (such as `sy19`'s rotation) has a `cid`
  that depends on it. The runner authors a `checkpoint` step's change as rules 3 and an `ack` step's as rules 2, so
  those `cid`s do not.
- **An empty `set`** writes nothing and creates no row.
