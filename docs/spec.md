# Stow sync: the merge engine and the to-do projection

This is an extract of the design document of Stow's sync. Section numbers are those of the full document, so they have gaps. The relay server (§13) is included, as far as the relay and its conformance suite in this repository need it. Not included: the app's store and its operations, the file format and migration, the hosting and deployment of a relay, and what the UI shows.

Rule ids defined here: **SY-n** (sync), **TX-n** (text graph), **SP-n** (split), **FK-n** (keys), **GC-n** (collection), **RP-n** (repairs), **P-n** (properties). Other prefixes that appear (for example TR, OR, CK, SC, SB, CV, TG, LS, SE, RO, IO, FS, BK) are rules of other documents of the app, which are not included.

---

## 2. Terms

- **Replica**: one device's data file. It is always complete: it works with no transport at all.
- **Change**: what one sealed group of mutations on one device produces. It has `(device, dseq)`, `prev`, `deps`, one HLC stamp, a `cid` and a body of **ops**.
- **Chain**: one device's changes linked by `prev`. Normally one per device; a fork gives a device two chains (§4.5).
- **Held set**: the changes a replica stores, delivered or not. **Delivered set**: the held changes whose `prev` and `deps` are all delivered, applied in causal order. It is always causally closed.
- **Causal past** `past(c)`: every change reachable from `c` through `prev` and `deps`, plus `c` itself. `a → b` (a happened before b) iff `a ∈ past(b)` and `a ≠ b`. Otherwise two changes are **concurrent**.
- **Summary**: per device, the tips `[dseq, cid]` of the held (or delivered) chains. It is a version vector with hashes.
- **Member**: a device with a delivered `hello` and no delivered `retire`.
- **Register**: the smallest unit that merges (§5). **Head**: a write or version that nothing else in the set causally follows.
- **Version**: one text value written by a text op, identified by its change's stamp, with parent versions = the op's `base`.
- **Branch**, **root**, **copy**: §7.4-§7.5.
- **State**: register heads, versions, tombstones and sets, after applying the delivered set (and the drafts, for the local view).
- **Projection**: the pure read-time function from state to what queries return: text merges, splits and copies, marks, repairs, rollover, ordering.
- **Draft**: a local, not yet sealed mutation, durable in the file. **Seal**: coalescing drafts into one change and giving it its `dseq`. A seal whose body would be above the body limit makes several changes, its **parts** (§12.1, SY81-SY88).
- **Transport**: a way to exchange summaries and changes (relay, folder, LAN). It never changes what merges.

---

## 3. The replication model

### 3.1 Requirement and approach

The requirement is that the result depends only on the **set** of changes, never on arrival order. Shapiro et al. call the guarantee *strong eventual consistency*: replicas that delivered the same updates are equal. This design gets it in the standard way for operation-based CRDTs:

- **Causal delivery.** A change is applied only after everything in its `prev` and `deps`. Kleppmann and Beresford (JSON CRDT §4.2) define `deps` for exactly this: "an operation can only be applied after all operations that 'happened before' it have been applied", and they name version vectors as the compact form.
- **Every register's apply function commutes for concurrent changes.** Causally ordered changes are applied in their causal order on every replica (§3.4).
- **Every decision that used to be a write is a projection.** Splits, merged texts, repairs, marks and rollover are pure functions of the state. They therefore cannot depend on when or in what batches changes arrived.

Nothing is decided at arrival. The split is recomputed from the version graph whenever it is read.

### 3.2 Layers

```
transports (relay | folder | LAN) --changes, summaries-->  held set
held set --causal delivery (§12.3)-->  delivered set --apply ops-->  state
own drafts --------------------------apply (local view only)------^
state --projection (§7)--> rows, lists, copies, marks --rollover rule (§7.11)--> query results
```

### 3.3 Rules

- **SY1** `state(S)` is a function of the delivered set `S` (and the rules version). Two replicas with equal delivered sets have byte-identical canonical states and identical projections. §19.3 P1 tests it.
- **SY2** The delivered set is causally closed. A held change whose `prev` or `deps` is missing waits in the buffer. It is still stored and forwarded (store-and-forward needs no delivery).
- **SY3** A local mutation runs on the view, which is `state ⊕ drafts`. Its ops are the diff of the view. They are appended to `drafts`, applied to the view, and committed in one atomic write.
- **SY4** Drafts are sealed (§12.1) before any received change is delivered. So every op of a change was authored on the exact causal past the change declares.
- **SY5** With no transport configured, the device seals and delivers its own changes and nothing else arrives. Single-device behaviour is this special case.
- **SY6** Transports are interchangeable. They only move changes, summaries and snapshots. Delivering the same set through any of them gives the same state.

### 3.4 Why this converges (argument; §19 tests it)

- Causally ordered ops are applied in causal order on every replica. Concurrent ops commute:
  - plain and `max` registers are op-based multi-value registers (each write removes only the heads in its own causal past) with a fixed resolution function;
  - versions, tombstones, cleared marks, hellos, retires and checkpoints are grow-only sets (union);
  - relations and positions are plain registers keyed by their key.
- Dedup by `cid` makes delivery idempotent.
- Projections read only the state.
- A snapshot (§12.7) is the state plus the summary it covers. Joining a snapshot is the state-based join of the same CRDTs:
  - multi-value heads join as in Almeida et al.'s `DotFun` (keep a head present in both states, or present in one whose dot the other's causal context does not cover);
  - the sets join by union.

  So union of sets ≡ join of states, which makes the join associative, commutative and idempotent.

---

## 4. Identity, clocks, causal metadata

### 4.1 Device id

- **SY10** `device.id` = 16 lowercase hex digits from 8 random bytes (`DeviceId::random`). It is created when the file first becomes format 2. `0000000000000000` is never assigned.
- **SY11** No server assigns or binds ids. A new id is made only when the file is created, at fork rotation (§4.5), and at rejoining after retirement (§4.6).

### 4.2 HLC

- **SY20** Stamps compare as byte strings, which is equal to `(l, c, device)` order (`Ord`). The device id is the tie-break.
- **SY21** One local event per **draft**, `Hlc::local(pt)`, where `pt` is the corrected physical time (§17), read once per mutation.
- **SY22** On delivering a change with stamp `m`, `Hlc::receive(m, pt)` (Kulkarni et al. Fig. 5). When `m.l > pt + 10 min` the local clock advances as if `m` were `(pt + 10 min, 0)`. For a snapshot, receive its greatest stamp.
- **SY23** `(l, c)` is persisted in `device.hlc` with every write.
- **SY24** Nothing is written with a derived stamp.
- **SY25** A sealed change has exactly one stamp, which is its last draft's stamp (§12.1). *(A part of a split seal has exactly one stamp too: its last draft's, or a new one from the device's clock, SY85. No stamp is issued twice.)* A text version's id is that stamp. A change writes at most one version per text lineage and field (§7.3). Without a fork, stamps are unique, because one device never issues a stamp twice.

### 4.3 Change identity, `dseq`, `prev`, `cid`

- **SY30** `dseq` starts at 1 and increases by exactly 1 per sealed change. Drafts have no `dseq`, so coalescing never leaves a gap.
- **SY31** `prev` = the `cid` of the same device's change `dseq - 1` (null for `dseq` 1). The chain is a hash chain, so one tip `cid` stands for the whole chain (the same idea as Syncthing's index id plus maximum sequence, and Kleppmann's hash graph).
- **SY32** `cid` = lowercase hex of the first 16 bytes of `SHA-256(canonical JSON of {v, device, dseq, prev, deps, hlc, enc, body})`. Keys are sorted, `deps` is sorted, and `body` is the base64 string. 128 bits gives a collision probability of about 10⁻²⁷ for a million changes; this is personal, non-adversarial data. The product phase adds signatures (§16).
- **SY33 Dedup**: a received change whose `cid` is held is dropped. A change whose recomputed `cid` differs from its `cid` field is rejected as corrupt; it is not a valid element, so rejecting it is the same on every replica. On delivery, `dseq == prev.dseq + 1` and `device == prev.device` are checked; a change that fails is never delivered (held as corrupt, reported).

### 4.4 Causal metadata (`deps`) and its size

- **SY35** `deps` = `[device, dseq, cid]` for every chain tip of the author's delivered set that advanced since the author's previous change (for `dseq` 1: every tip). Sorted. The author's own chain is covered by `prev` and never listed.
- **SY36** Full causal past: `vv(c) = vv(prev) ⊔ deps(c) ⊔ {c.device: c.dseq}`, as a version vector over chains. A replica keeps `vv` of each chain's tip (needed for the next change of that chain), not of every change.
- **SY37** Causal test for a dot `d` (a `cid` at `(device, dseq)`) against a change `w`: `d ∈ past(w)` iff `vv(w)[d's chain] ≥ d.dseq`. Without forks, the chain of a device is the device. With a fork, the chain index decides which branch a tip lies on.
- **Size**: the envelope is about 200 bytes plus about 60 bytes per `deps` entry. A device that edits without receiving has empty `deps`. After a pull from three other devices there are 3 entries. With about 200 changes a day after coalescing, that is about 40-80 KB of metadata a day per account. This is an estimate, not measured.
- Why version vectors and not only hash heads: they give the per-member knowledge that GC needs (§12.8) and an O(1) causal test (SY37), and `prev` hashes still pin the content. Almeida et al. §6 show that a causal context compresses to a version vector under causal delivery. Kleppmann's BFT paper §3.1 is the all-hash alternative, kept in mind for the product phase.

### 4.5 Forks: a file restored from backup or cloned (dseq reuse), detected without a server

- **SY40 Detection**: a replica holds two changes with the same `device` that are not on one `prev` chain (same `dseq` and different `cid`, or a change whose `prev` is not on the known chain). Every summary exchange shows it: a tip for my own id that is not in my chain means *I* was restored or cloned.
- **SY41 Before writing**: if a peer, the relay or the folder holds my own changes beyond my tip, and they extend my chain (`prev` = my tip, recursively), I adopt them: deliver them, set `next_dseq` and `tip`. No fork arises. A device therefore exchanges summaries with every reachable transport before it seals its first change after opening the file.
- **SY42 After writing** (offline after a restore): both branches are valid changes with distinct `cid`s. Every replica keeps and delivers both. The chain index records two chains for that device. Their stamps can collide only if the clock went back past the lost changes. SY25 then fails, so a base that names a colliding stamp refers to both versions, which are concurrent (TX1). The LWW tie is canonical JSON.
- **SY43 Rotation**: the device whose id forked:
  1. draws a new id;
  2. seals a `hello` under the new id, with `deps` covering both branches;
  3. seals `retire {device: old}`.

  The old id's chains are frozen. Changes it already published stay valid forever. Nothing is lost and nothing is decided by a server.

  "The device whose id forked" is every replica whose own id is the forked one, so the original and the restored copy **both** rotate, each to its own new id, as soon as each has delivered the other's branch. Neither knows which one is "the restored copy". The other devices do not rotate.
- Prevention is not attempted. Any marker kept beside the file (keychain, preferences) is restored or migrated together with it on macOS and iOS, so it proves nothing. That is an assumption from platform behaviour and was not tested.

### 4.6 Membership and retirement

- **SY45** `hello {}` is the first change of a device id that takes part in sync. Format-2 creation writes it, and so do rotation and rejoining. Members = devices with a delivered `hello` minus those with a delivered `retire`. Membership only affects GC (§12.8); every device's changes are delivered regardless.
- **SY46** `retire {device}` is written by any member (removing a device, or rotation). A retired device no longer holds back GC. Its changes are still delivered whenever they arrive, so nothing it wrote is lost. If it comes back and sees its own retirement, it rejoins under a new id (§15.5).

---

## 5. Registers

### 5.1 Kinds

| Kind | State | Apply op `w` | Value |
|---|---|---|---|
| `lww` (and `once`) | heads: `{value, stamp, dot}`, normally 1 | drop heads `h` with `h.dot ∈ past(w)` (SY37); add `w` | `LwwValue::merge` over the heads: greatest stamp; equal stamps → greater canonical JSON |
| `max` (`updated_at`) | heads as above | as above | `merge_max` over the heads |
| `title`, `notes` | versions `{stamp, parents, text}` (grow-only) | add a version | §7.3-§7.6 |
| `marks` | none stored | — | derived adds minus the cleared set (§7.7) |
| tombstones, cleared marks, hellos, retires, checkpoints | grow-only sets | union | §7.8, §7.7, §4.6, §7.16 |

- Why causal LWW and not plain max-stamp: the receive bound (pt + 10 min) means a device that saw a far-future write can produce a *smaller* stamp for its causally later edit. Plain LWW would then let the stale far-future value beat the edit the person made after seeing it. With heads, a causally later write always replaces what it saw. Stamps break only true concurrency, which is LWW by HLC where it applies.
- This is the multi-value register (Kleppmann and Beresford §3.1; Almeida et al. Fig. 14) with an LWW read. In the usual case there is one head.
- `once` registers (`created_at`, `split_from`, `task_id`) are written only by creation. Concurrent creations of the same id (same import on two devices) resolve as `lww`.

### 5.2 Catalogue

| Entity (`t`) | Registers |
|---|---|
| `task` | `title: title`; `notes: notes`; `bucket: lww = {is_inbox, is_someday, scheduled_at, project_id}`; `section_id`; `area_id`; `due_at`; `life: lww = {status, completed_at}`; `deleted_at`; `created_at: once`; `updated_at: max`; `split_from: once`; `conflicts: marks` |
| `project` | `title: lww`; `notes: notes`; `area_id`; `schedule: lww = {scheduled_at, is_someday}`; `due_at`; `life`; `position`; `deleted_at`; `created_at: once`; `updated_at: max` |
| `section` | `project_id`; `title`; `position`; `status`; `deleted_at`; `created_at: once`; `updated_at: max` |
| `area` | `title: lww`; `notes: notes`; `position`; `deleted_at`; `created_at: once`; `updated_at: max` |
| `tag` | `title`; `color`; `deleted_at`; `created_at: once`; `updated_at: max` |
| `checklist_item` | `task_id: once`; `title`; `done`; `position`; `deleted_at`; `created_at: once`; `updated_at: max` |
| `device` | `name: lww`; `created_at: once` |
| relation `task_tags` / `project_tags` / `area_tags`, key `(owner, tag)` | one `lww`: `{position}` = attached, null = detached |
| position, key `(list_id, entity_type, entity_id)` | one `lww`: fractional key or null |

BK1's four fields stay one register, so no merge can produce `is_inbox && project_id != null`. Project and area titles stay `lww`.

### 5.3 Text register contents

- State: every non-absent version `{stamp, parents: [stamps], text}` written on that entity and field. Versions are never removed except by a checkpoint (§7.16).
- Op: `{text, base: [stamps]}`. `base` = the **displayed versions** of the field in the author's view (TX7): one stamp normally, several after a clean merge, `[]` for a new row. The base text is not sent, because it is the text of versions the receiver already has (causal delivery guarantees that).
- One version per lineage and field per change (SY25). The store keeps this: import emits one change per row (§7.13), and no other operation writes the same field of two tasks of one lineage. Materialization (SP26) does: a change that edits `E`'s notes while `E` has an unwritten copy `K` writes `K`'s notes (base: its displayed versions) and `E`'s, with one stamp, and `K`'s lineage contains `E`. TX1 still resolves a later parent stamp to one version, because it looks in the writing entity first: a version on `K` naming that stamp finds `K`'s, a version on `E` finds `E`'s. When `E`'s version is later handed to `K` (SP21), `K` displays both and the stamp names both, TX1's shared stamps (rules 4), vector `sp21`.

---

## 6. Wire format

### 6.1 Envelope (transport-visible JSON)

```json
{
  "v": 1,
  "cid": "5d41402abc4b2a76b9719d911017c592",
  "device": "9f3e1a2b3c4d5e6f",
  "dseq": 42,
  "prev": "7d793037a0760186574b0282f2f435e7",
  "deps": [["aaaaaaaaaaaaaaaa", 17, "c4ca4238a0b923820dcc509a6f75849b"]],
  "hlc": "01a1deb4724b-0000-9f3e1a2b3c4d5e6f",
  "enc": "json-v1",
  "body": "<base64 of the body bytes>"
}
```

- `enc`: `json-v1` = UTF-8 JSON as in §6.2. Any other `enc` is an application's encoding layered over `json-v1`, for instance `aead-v1+json-v1` for a body that is ciphertext of a `json-v1` body. `cid` covers the encoded bytes, so such an encoding changes no rule.
- The engine has no cipher and no key. The application gives a replica a `BodyCodec` (`crates/engine/src/change.rs`): it names its `enc`, turns the `json-v1` bytes of a new change into the body bytes, and turns a received body with that `enc` back. It is also given the canonical JSON of `{v, device, dseq, prev, deps, hlc, enc}` and should bind the body to it (an AEAD's associated data), so that a transport cannot move a body under another header. A body no codec opens (no codec, another key, altered bytes) is held and forwarded like any unknown encoding (SY80), never marked corrupt. A replica reads `json-v1` changes with or without a codec. The codec's bytes count against the body limit (§14).
- `deps`, `prev`, `dseq` and `hlc` stay in clear text so that any transport (or a relay that never decrypts) can compute summaries and order pages. Under E2EE this leaks activity metadata, which is recorded in §21.

### 6.2 Body (`json-v1`)

```jsonc
{
  "rules": 1,                    // merge-rules version (SY80), starting at 1
  "ops": [
    { "op": "set", "t": "task", "id": "0193a1b2-…",            // creation: every register
      "v": { "title": { "text": "Buy milk", "base": [] }, "notes": { "text": "", "base": [] },
             "bucket": { "is_inbox": true, "is_someday": false, "scheduled_at": null, "project_id": null },
             "section_id": null, "area_id": null, "due_at": null,
             "life": { "status": "open", "completed_at": null }, "deleted_at": null,
             "created_at": "2026-11-15T10:00:00.000Z", "updated_at": "2026-11-15T10:00:00.000Z" } },
    { "op": "set", "t": "task", "id": "0193a1b2-…",            // update: changed registers only
      "v": { "notes": { "text": "2 litres\noat", "base": ["01a1deb4724b-0000-9f3e1a2b3c4d5e6f"] },
             "updated_at": "2026-11-15T10:00:05.000Z" } },
    { "op": "rel", "r": "task_tags", "owner": "0193a1b2-…", "tag": "0193a1b9-…", "v": { "position": "a0" } },
    { "op": "pos", "list": "inbox", "et": "task", "eid": "0193a1b2-…", "v": "a0V" },
    { "op": "purge", "t": "task", "id": "0193a1b5-…", "successor": { "t": "project", "id": "0193a1c0-…" } },
    { "op": "clear", "task": "0193a1b2-…", "mark": "01a1deb47100-0000-bbbbbbbbbbbbbbbb" },
    { "op": "hello" }, { "op": "retire", "device": "aaaaaaaaaaaaaaaa" },
    { "op": "checkpoint", "cuts": [["task", "0193a1b2-…", "notes", "01a1deb4724b-0000-9f3e1a2b3c4d5e6f"]] }   // rules 3
  ]
}
```

- **SY47** Every op takes the change's `hlc` as its stamp and the change's `cid` as its dot. Snapshots are not changes; they carry per-head stamps and dots (§12.7).
- **SY48** Unknown register names are kept in the row's `x` map as `lww` heads and written back in snapshots (§16).
- **SY49** Op order inside a change is the diff order: creations, updates, relations and positions, purges, clears. Because every op of a change has the same stamp and dot, order inside a change matters only where one op names a row that another creates.
- An empty `ops` list is a valid change (an **ack**, §12.8).

---

## 7. Merge rules and projections

Projection order: tombstones and successors (§7.8, §7.10), then text assignment and splits (§7.3-§7.6) with copies and their overlay, then marks (§7.7), then repairs (§7.9), then rollover (§7.11), then ordering (§8, SP25).

### 7.1 Plain registers, relations, positions

- **SY50** `set` on an id with no row creates it. Registers the op does not name read as the format default, with no head. Rows only appear this way after a partial snapshot or a relation that names a row not created yet.
- **SY51** Ops naming a tombstoned id (entity, owner or tag) are ignored by the projection, except for text retargeting (§7.10).
- **SY52** Relations and positions merge per key. Two devices adding different tags keep both. A detach beats a concurrent attach of the same tag only by stamp. A detach that the attach's author had seen loses to the attach (causal).

### 7.2 Consequences that need no rule

Edits to different registers both survive. Complete versus cancel: the later concurrent `life` wins, with `completed_at`. Move versus schedule: the later concurrent `bucket` wins as a whole (the deliberate cost of BK1).

### 7.3 The text version graph (TX1-TX7)

For one field `f` (title or notes):

- **TX1** `anc*(v)` = `v` and every version reachable through `parents`. Parent stamps are resolved in the lineage of the entity that wrote `v`: the entity, then its `split_from` chain, then (for a conversion successor) its purged predecessor, and the first entity holding that stamp in `f` wins. A stamp held by two versions in that place (only after a fork, SY42) refers to both. `anc*(X) = ∪ anc*(x)`.
  **Shared stamps (rules 4).** One change can write `f` on two entities of one lineage: a copy materialized together with an edit of its original (SP26, §5.3), so the original's version and the copy's have one stamp. If the original's version is later in the branch handed to the copy (SP21), the copy displays both under that stamp, and a base naming it means both. So a parent stamp also names every version with that stamp on a later entity of the lineage that is in `assigned(C, f)`, where `C` is the writer's context task: the entity itself if it is a task, else the first task of its lineage (a converted task, whose displayed versions a conversion names, SY70). `assigned` depends on the graph, so the projection repeats with the parents it adds until none is added (they only grow, so it ends; it is a function of the set). Vector `sp21`.
- **TX2** `heads(X)` = the elements of `X` that are not a strict ancestor of another element of `X`.
- **TX3** `MCA(X, Y)` = `heads(anc*(X) ∩ anc*(Y))`, the maximal common ancestors. Absent versions (§7.16) are excluded.
- **TX4** `base(X, Y)`:
  - `""` if `MCA(X, Y)` is empty (two creations of the same id, for example the same import on two devices);
  - otherwise `merged(MCA(X, Y))` if that is clean;
  - otherwise the text of its greatest-stamp element.

  This is git's "recursive" idea, defined on the graph. The recursion terminates because MCA elements are strict ancestors of both arguments when `X ∪ Y` is an antichain.
- **TX5** `merged(S)` for an antichain `S`:
  1. Sort `S` by stamp ascending, with equal stamps by text bytes. This is the fixed fold order that diff3's lack of associativity requires.
  2. `acc = {s₁}`, `t = text(s₁)`.
  3. For each next `sᵢ`:
     - notes: `r = diff3::merge(base(acc, {sᵢ}), t, text(sᵢ))`;
     - title: `r = Clean(t)` if `text(sᵢ) == t`, else `Conflict`.
  4. On `Conflict`, `merged(S)` is a conflict. Otherwise `t = r` and `acc ∪= {sᵢ}`.
- **TX6** For a set `S` of size 1, `merged(S) = text(s)`.
- **TX7** **Displayed versions** of a field = the version set whose merged text is shown: `G` for a task (§7.4) and all heads for a project or area (§7.6). They are the `base` of the next edit, so an edit supersedes exactly what its author saw (MV register "write overwrites all values read", Almeida et al. §6).

### 7.4 Task title and notes: winner group and losing branches (SP1-SP8)

`assigned(E, f)` = versions written on `(E, f)`, plus the branch handed to `E` if `E` is a copy (§7.5), plus retargeted versions if `E` is a conversion successor (§7.10). `H = heads(assigned(E, f))`.

- **SP1** `|H| = 1`: shown as is.
- **SP2 Ranking.** If `|H| > 1`, rank the heads:
  1. `O* = MCA` of all of `H`.
  2. Each head's **side root** `σ(h)` = the smallest-stamp element of `heads⁻¹(anc*(h) \ anc*(O*))`, that is, of the minimal elements of `h`'s ancestry above the common point. It is the first edit on that side after the sides diverged.
  3. Group the heads by side root. Order the groups by side-root stamp, descending.
  4. Rank inside each group recursively by the same rule (with that group's own `O*`). The result is a total order `h₁, h₂, …`.
- **SP3 Winner group.** `G = {h₁}`. For `i = 2…`: if `merged(G ∪ {hᵢ})` is clean, `G ∪= {hᵢ}`; else `hᵢ` loses.
- **SP4** `E` shows `merged(G)`, and its displayed versions are `G`.
- **SP5 Losing branches.** For each losing head `h`, `root(h)` = the smallest-stamp minimal element of `anc*(h) \ anc*(G)`. Losing heads with the same root form one branch, `B = ∪ (anc*(h) \ anc*(G))`, which goes to one copy (§7.5).
- **SP6 The rule, restated.** "The original keeps the later version": the side whose first divergent edit is later. In the common case of one edit per side, that is exactly the later edit. With several edits per side, comparing first divergent edits is what keeps the winner **stable**. If a device that has not seen the split keeps typing on the losing side, its versions are descendants, so no side root changes. The winner never flips and the copy keeps its id. Comparing latest edits would hand the original to whoever typed last, move the other side's edits into a new copy, and orphan what was done to the old copy.
- **SP7** The ranking uses only stamps and the graph, and the merges use only versions, so the result is a function of the set.
- **SP8** Titles: "clean" means equal text (TX5), so identical concurrent titles never split.

### 7.5 Copies (SP20-SP29)

- **SP20 Id.** `K = split_copy_id(E.id, root stamp)`. If the same change is the root of the losing branch in both title and notes, both fields go to the **same** copy (one split).
- **SP21 Copy's text.** `assigned(K, f)` = the branch `B`, plus versions written on `(K, f)`. A device that never saw the split keeps writing on `E` with bases in `B`. Its versions extend `B`, so its text shows in `K`. This is the **redirect**, a consequence of SP5 with no extra rule. If `K` itself has several conflicting heads, `K` splits recursively (copy id derived from `K`).
- **SP22 Copy's other registers (overlay).** For each non-text register `r`: if any op wrote `(K, r)`, the heads of `(K, r)` are used. Otherwise `K.r` = `E`'s projected `r` (after `E`'s own overlay, if `E` is a copy). Further: `split_from = E.id`; `created_at = E.created_at`; `updated_at = max(E.updated_at, K's own)`. A text field in which `K` is not a losing copy reads `E`'s displayed text and versions, unless written on `K`.
- **SP23 Checklist.** For each live item `I` of `E`, `K` has `I' = split_item_id(K, I.id)`, whose registers are `I'`'s own heads if written, else `I`'s. Items created on `K` are ordinary rows.
- **SP24 Tags.** For each tag, `(K, tag)` is its own register if written, else `(E, tag)`.
- **SP25 Order next to the original.** A task with no position row in list ℓ uses its `split_from`'s rank there. The final tie-break of every list order (OR2, OR3, OR4, LS6, LS8, SE5) becomes the split path `path(T) = path(split_from) ++ [T.id]`, compared element-wise with a shorter prefix first. A copy therefore sorts right after its original.
- **SP26 Materialization (store behaviour).** When a device that **shows** the split writes to `K`, or to `E` while `E` has copies that were never written, the same change first writes the copy's whole row as displayed: every register (text included, with base = its displayed versions), its checklist items and its tag relations. From then on the copy no longer follows `E`. For example, completing the original on that device leaves the copy open. Two devices may materialize one copy concurrently: same id, causal LWW per register, so they converge. Writing a copy of a copy materializes only that copy, so its `split_from` can name a copy that has no row. TX1's lineage and SP21's hand-over then continue through that row-less copy to the original it was derived from (its id is `split_copy_id(original, root)`); the engine finds it when it derives that copy (vector `sp18`).
- **SP27 A device that never saw the split.** Its non-text edits to `E` (complete, move, delete) also show on copies that were never written, because they follow `E`. Its text edits redirect per SP21.
- **SP28 Purge of the original.** A copy that was never written vanishes with `E`: it follows a row that no longer exists, and purge wins over edits. A materialized copy is an ordinary task and survives. Its `split_from` names a tombstone, and its mark (if any) shows "the other copy was permanently deleted".
- **SP29 Copy ids are stable** under continued typing on any side and under arrival of edits that build on the existing sides. §7.15 lists when a copy can still appear or go away.
- **SP30 A purged copy's branch is gone (rules 2).** For a task `X` and field `f`, let `K = split_copy_id(X, stamp(r))` for a version `r` of `assigned(X, f)`, and let `P` be `K`'s effective purge (SY63). If `P` names **no successor** (a conversion's text continues in the project, SY70-SY71): partition `heads(assigned(X, f) ∩ past(P))` (what the purging device showed, SP2-SP5); for the branch `B` rooted at `stamp(r)` and the winner group `G`, the winner side is `W = anc*(G) \ anc*(B)`. Every version of `assigned(X, f)` whose ancestry meets `B` and does not meet `W` is **superseded**: removed from `assigned(X, f)` before SP1-SP5 (unless that would leave nothing). That is the branch itself and later versions that only continue it (a device that never saw the split or the purge typing on that side, SP21); an edit that also builds on the winner side (made where both sides showed merged) is an edit of the original and stays. `past(P)` is fixed, so the rule is a function of the set and later arrivals never revive the branch. A plain purge of a copy therefore also ends its conflict: no copy is derived again and no mark shows. Superseded versions count as hidden coverage (P8). Vector `sp20`; properties: the naive partition of P2 applies SP30 on plain sets, and P9 / the store property tests assert that a purged copy's displayed heads are never displayed again on a replica that has the purge.

### 7.6 Projects and areas

- Titles: causal LWW.
- Notes: graph as §7.3. If `merged(heads)` is clean, it is shown. Otherwise the text shown is `merged(G) + "\n\n- - -\n\n" + merged(B₁) + "\n\n- - -\n\n" + …`, using SP2-SP5's ranking and branches. No copy and no mark. The displayed versions are all heads, so the next edit supersedes the divider text.

### 7.7 Conflict marks (SP40-SP44)

- **SP40 Add half (derived).** For each copy `K` of `E` that the current projection derives (a losing branch exists), both `E` and `K` get the `ConflictMark {id: root stamp of the branch, with: the other task, fields}`. A materialized copy whose branch no longer loses (§7.15) gets no mark: there is no conflict any more.
- **SP41 Remove half (ops).** `clear {task, mark}` adds `mark` to that task's cleared set. `MarkSet` semantics apply: union, and a cleared id never returns. Since the id is the specific branch root, a **new** conflict on the same task has a new id and shows again.
- **SP42** The store emits `clear` for both tasks of a mark present **in the author's view** as part of:
  - `updateTask`, `setTaskDone`, `cancelTask`, `reopenTask`, `deleteTask`, `setTaskTags`;
  - the checklist operations;
  - `convertTaskToProject` and `dismissConflict(task_id)`.

  `reorder` does not emit it. A mark whose id is the stamp of one of the device's own drafts (the local version is the losing branch, which needs the other device's clock to be far ahead, SY22) is named by the `clear` as that version is sealed, and so is the copy when it has no row (its id is derived from that stamp, SP21): SY86.
- **SP43** A device that never saw a mark cannot clear it.
- **SP44** Marks are part of `TaskRow`.

### 7.8 Trash, purge, tombstones (SY60-SY64)

- **SY60** Trash = the `deleted_at` register. Restore = a write of null, plus the TR6 / TR7 registers.
- **SY61** `purge` adds `{t, id, stamp, dot, successor}` to the tombstone set. The projection drops the row and everything owned by it: relations, positions, checklist items. TR10's cascade is emitted as explicit purge ops.
- **SY62** A tombstone wins over every op naming the id, whenever it arrived, except text retargeting (§7.10). It cannot be undone.
- **SY63 Two purges of one id**: the effective successor is the one in the purge with the greatest stamp (equal stamps: greater canonical JSON of the successor). Example: two devices concurrently convert the same task. Both new projects exist; retargeting (§7.10) goes to the effective successor only.
- **SY64** Tombstones are kept forever, about 100 bytes each.

### 7.9 Dangling-reference repair, at read time (RP1-RP5)

The stored registers keep what was written; the projection shows the repaired value.

- **RP1** A task whose `bucket.project_id` is tombstoned is shown with `project_id = null`, `section_id = null`, and `is_inbox = (scheduled_at == null && !is_someday)`. A dated or Someday task stays in Today, Upcoming or Someday.
- **RP2** A task whose `section_id` is tombstoned is shown with no section.
- **RP3** A section of a tombstoned project is shown as purged.
- **RP4** Relations, positions and checklist items of tombstoned owners or tags are not shown.
- **RP5** Not repaired (the app tolerates these): a trashed (not purged) project, a section of another project, a soft-deleted area.

A later edit of the task writes real values, which then need no repair. Since nothing is written, repairs cannot conflict and cannot travel.

### 7.10 Conversions (retarget concurrent text)

- **SY70** `convertTaskToProject` emits the project (its `notes` with base = the task's displayed notes versions, so the project's notes graph continues the task's), the tags, the new tasks and positions, then `purge T` with successor `P`. Copies of `T` are materialized first (SP26).
- **SY71** Text versions **assigned** to `T` (§7.4: written on `T`, or in a branch handed to `T` as a copy, SP21) whose change is **concurrent with the purge** (not in `past(purge)`) are retargeted:
  - notes versions join `assigned(P, notes)` and are merged under §7.6 (merge, or the divider);
  - title writes act as concurrent `lww` writes on `P.title` with their own stamps and dots.

  Other ops on `T` are ignored (SY62). Writes in `past(purge)` need no retargeting: the converting device already included them.
- **SY72** `convertSectionToProject`: concurrent writes to the section's `title` become concurrent `lww` writes on `P.title`.

### 7.11 Rollover as a display rule

- **SY75** Rollover is never written. `device.local_day` is set by `rollover(today)`. An active, open task with `scheduled_at < local_day` is returned with `scheduled_at = local_day`. Projects never roll (RO2).
- **SY76** `rollover` returns the count of tasks whose displayed date changed. If it is positive it emits `Change { origin: Local, touched: [Tasks] }` with no op and no file write.
- **SY77** A mutation that writes `bucket` writes the displayed date. Exception: when it chooses no date or list and the task stays overdue (a project move, the first write of a conflict copy), it writes the planned day, so the task stays overdue. Closing or trashing an overdue task writes the displayed date and keeps the planned day beside it in the register `frozen` (outside the catalogue, kept by SY48); a reopen or a restore in place writes the planned day back. An import writes the days of its file. This is what a device writes, not how changes merge, so it needs no new `rules` version (SY80).
- Why: written rollover would be N identical writes a day and cross time zones. As a display rule it cannot conflict.

### 7.12 Settings

Settings are per device and are not synced: setting one emits no op.

### 7.13 Import and reset

- **SY78** `importDocument` emits:
  - `purge` for every current row not in the file (Trash included, IO9);
  - one change per imported row, each writing every register. Text bases = the current displayed versions when the id exists, so they supersede rather than split.

  Imported ids that are tombstoned are given fresh ids (with references remapped), since a tombstone can never be undone.
- **SY79** `resetAllData` = purge everything. Disconnecting is separate and keeps the data.

### 7.14 Rules versions

- **SY80** Each body names `rules`. A change with `rules` above what the device supports is **held and forwarded but not delivered**, and causal delivery then also holds back everything that depends on it. The device keeps working and its own new changes are delivered locally.
- A new rules version is needed for any change to §7, §8's FK-1 meaning, the TX/SP definitions, or the diff3 pin. Devices keep the code of every old rules version they have seen.
- **Rules 2** adds SP30. A rules-2 engine writes `rules: 2`, delivers rules 1 and 2, and holds 3 and above. It applies SP30 to every plain purge of a copy it holds, including purges written under rules 1: the projection is one function of the set, not one per body. A rules-1 device holds every rules-2 change (and what depends on it), so it never projects a set that contains one; on a set of rules-1 changes only, a rules-1 and a rules-2 device can differ where a copy was purged (the rules-1 device keeps showing §7.15 case 6). Accepted: one person's devices are expected to update together.
- **Rules 4** adds TX1's shared-stamp parents, a projection rule like SP30 with no op change. A rules-4 engine writes `rules: 4` on every body (a checkpoint with cuts included), delivers rules 1-4 and holds 5 and above, and applies the rule to every set it holds, bodies of rules 1-3 included. A rules-3 device holds every rules-4 change: it would project a set holding one differently, though only where a copy's handed branch carries a stamp its own materialization also has. The merge vectors pin the rules their bodies were written with (the runner authors a checkpoint step as rules 3 and an ack as rules 2); `sy19`'s rotation is authored by the engine.
- **Rules 3** gives `checkpoint` its cuts (§7.16): `{op: "checkpoint", cuts: [[t, id, field, stamp], …]}`, sorted and unique, at least one. A body is written with the lowest rules version that reads it: rules 3 only when it has a checkpoint with cuts, rules 2 otherwise, so a device not yet updated keeps delivering everything until the first checkpoint and holds checkpoints and what depends on them. *(In practice that is nearly everything after it: the author's next change has the checkpoint as `prev`, and every device that delivered it names it in `deps`. A build before rules 3 also cannot parse a snapshot whose `state.checkpoints` has cuts. So a device left on rules 2 stops receiving within about a day of the first checkpoint, which is written only once more than 500 versions can go.)* A `checkpoint` without cuts (rules 1 and 2) has no effect.

### 7.15 When a copy can appear or disappear (the exhaustive list)

Because splits are projections, these are function-of-the-set effects. No case loses text.

1. **Appears**: a new concurrent head conflicts with the winner group (the normal split), or continued typing makes an absorbed head conflict.
2. **Disappears, absorbed**: continued typing makes a losing branch merge cleanly with the winner group. The branch's text is then merged into the original. A copy that was never written goes away. A materialized copy stays (with its own text), so the text exists twice: duplication, not loss.
3. **Disappears, merged**: a device whose view showed the two sides merged (clean at that time) wrote an edit on top of both. That is only possible if they were mergeable, so this is case 2.
4. **Restructured**: a head from a device that forked below the current common point (a very stale device) arrives and outranks the existing sides. The old winner and the old copy then land in copies under new ids. Materialized copies stay, with possible duplication.
5. **Purge** of the original (SP28).
6. **Purge of the copy itself**, or a restructure (case 4) that hands the branch to a copy that was purged. Purge wins; the text is gone with the purged task. *(Fixed by SP30, rules 2; the history follows.)* *(Before SP30:)* the branch handed to a copy is stored on the **original** (SP21), so purging the copy leaves those versions as heads of the original's graph. If a later edit of the original makes them merge cleanly (case 2), the purged text comes back in the original, and an edit that returns to the common ancestor's text shows the purged branch's text instead of what was typed (the store property tests, seed 130067353458: the original said `delta`, the purged copy `eps`, their ancestor `beta⏎gamma`; typing `beta⏎gamma` into the original shows `eps`). Purge-wins is not kept for such text. A fix needs a rule, for example "a purge of a copy supersedes the versions handed to it", and therefore a rules version (SY80). *(SP30, rules 2; vector `sp20` reproduces the seed's shape.)*

§19.3 P9 asserts that copies change only for these reasons.

### 7.16 Checkpoints: collapsing text history (GC-1 to GC-4)

- **GC-1** A `checkpoint` op is written by a member when its delivered set lets it collapse history (§12.8). Its effect is a function of `past(C)`, the checkpoint change's causal past. For each text register, `cut(C)` = the latest version `s` in `past(C)` such that:
  - every member of `past(C)` has, in `past(C)`, a change whose causal past contains `s`'s change. That is Baquero et al.'s causal stability (Def. 5.1): nothing concurrent with `s` can still come from those members;
  - every version of the register in `past(C)` is an ancestor-or-self or a descendant-or-self of `s` (`s` is a **cut**).
- **GC-2** Versions strictly below `cut(C)` are **absent**: their texts may be deleted, and parent links to them are ignored by every rule (TX3). "Absent" is defined by the presence of `C` in the set, so it is monotone and the same on every replica, whether or not a replica still holds the bytes.
- **GC-3** A late version whose parents are all absent (a device that joined from an old snapshot, a forked or retired device returning) is a root. Against current heads, TX4 then gives base `""`, which usually means a split. This is the conservative choice: a stale base could silently undo edits, while `""` keeps both texts.
- **GC-4** Concurrent checkpoints each define their own cuts, and absence is the union. Collapse is a storage optimization; it never changes a projection for versions at or above every cut. §19.3 P11 checks that against an engine that never collapses.
- **The cuts travel in the op** (rules 3, §7.14) instead of being recomputed by every replica from `past(C)`. A replica whose own history was already collapsed by an earlier checkpoint, or that joined a snapshot, could not recompute the same cut from what it holds; an explicit cut makes absence the same function of the delivered set everywhere. **GC-2 as applied**: a version of the cut's register is absent when its change is in `past(C)` and its stamp is below the cut's. That equals "strict ancestor of the cut" because the author checked that every version of the register in `past(C)` is comparable with the cut, and stamps grow along causality; the author also checks that the versions below the cut are exactly those with a smaller stamp (a fork's stamp collision skips the register). *(Correction: "stamps grow along causality" is false under SY22's receive bound, which can give a descendant a smaller stamp than its ancestor; the exactness check is what keeps GC-2 as applied equal to "strict ancestor". As first built it compared only the counts, which can match with different sets: an ancestor with a greater stamp and a descendant with a smaller one. The cut then made a head absent and changed the projection (the sync property tests P11 seeds 13000054 and 77777780). It now compares the sets; vector `gc04`. No rules change: the fix is in which cuts an author writes, not in what a delivered cut means, and checkpoints already written keep their meaning.)* Absent versions are deleted from the state when the checkpoint is delivered, and again after every snapshot join (the other side may carry them). Checkpoints and their cuts are kept forever in `state.checkpoints` and in snapshots.
  **The author's restrictions** (collapse is optional, so each keeps a register whole rather than risk a projection change; P11 and P8 fail without the lineage one): ancestry is followed within the register's own row; rows in a TX1 lineage are skipped (a `split_from`, the target of one, a purged row, a purge's successor); a version that a version on another row names as a parent is never cut below (a parent below a delivered cut of the naming register is absent, GC-2, and is not such a reference: counting it stopped every row whose version shares that stamp, the rows one change wrote, from being cut once the first of them collapsed). **Stability** (GC-1's first condition): every other member's latest delivered change holds `s`; the author counts as holding it (`C` itself is in `past(C)`). A member that never writes after receiving holds back nothing once it acks (§12.8).
  **When**: the store's `compact` (§12.8) writes one when the cuts would make more than 500 versions absent and this device's last checkpoint is a day old, at most 4 000 cuts per checkpoint (about 90 bytes each, far under §14's body limit). Measured on the 10 000-task fixture: a single device collapses its own history at once (it is the only member).

---

## 8. Ordering keys

- **FK-1** Keys come from `frac.rs` (rocicorp/fractional-indexing 4.0.0, default alphabets), cross-checked against the library's own outputs. They are generated only on the writing device, so other devices never recompute them.
- **FK-2** Equal keys (two devices inserting between the same neighbours) are ordered by the existing tie-break (`created_at`, kind, the split path of SP25). The relay cannot read bodies and must not decide, so Figma's server-side reassignment is unavailable.
- **FK-3** `reorder(list, items)`:
  1. `k[i]` = the item's current key in this list (none if absent).
  2. Keep `S`: the longest subsequence of `items` whose keys exist and are strictly increasing. Among equally long ones, keep the one this finds: `len[i] = 1 + max len[j]` over `j < i` with `k[j] < k[i]`; end at the smallest `i` with maximal `len`; the predecessor is the smallest `j` with `len[j] = len[i] - 1` and `k[j] < k[i]`. Duplicate keys can never both be kept, so they are re-keyed.
  3. Each maximal run of non-kept items between kept neighbours `lo`, `hi` (null at the ends) gets `generate_n_keys_between(lo, hi, run length)`.
  4. Only those items get `pos` ops. One drag of one item is one op.

  An empty list is a no-op, and ids are still not checked (OR5).
- **FK-4** Other places that wrote integers:
  - CK2 and SC2 take `generate_key_between(last, None)`.
  - TG2, TG3 and TG5 keep the keys of tags that are still attached where the order allows (FK-3 on the tag list).
  - CV3, CV4 and CV8 use `generate_n_keys_between(None, None, n)`.
  - SC4, SB4 and SB5 use FK-3.
  - SB3's lazy positions are assigned once per group, in title-key order.
  - SC7 and CV8 move keys across list ids unchanged (a null for the old key, the same key under the new list).
  - The renumbering in SC7 and CV9 is dropped.
- **FK-5** Comparators keep their logic; ranks become strings.

---

## 12. Per-device logs, delivery, summaries, transports

### 12.1 Drafts, coalescing and sealing

- A mutation appends a draft (stamp from `Hlc::local`, ops) in the same atomic write as the view.
- **Coalescing** (drafts only):
  - a register written in an earlier draft and again in a later one keeps only the later write;
  - a text chain inside the drafts collapses to one version with the earliest draft's base;
  - drafts left with no ops vanish.
- **Seal** when any of these happens:
  - 2 s with no new draft, or 10 s after the oldest draft;
  - before delivering any received change (SY4);
  - before any transport computes a summary;
  - when the app goes to the background or quits.

  Sealing makes one change with `dseq = next_dseq`, `prev = tip`, `deps` per SY35 and stamp = the last draft's stamp. It is then added to `held` and delivered locally. Draft version ids are replaced by the sealed stamp; the store maps the editor's held bases. A `clear` among the drafts that names a draft's stamp (SP40: the mark's id is a text version's stamp) names the sealed stamp instead, and a cleared task that is the unwritten copy of that mark (`split_copy_id(the other task, the draft's stamp)`, SP21) is named by the id it has under the sealed stamp (SY86).
- Re-stamping coalesced writes with the last draft's stamp cannot change any outcome. No remote change was delivered in between (SY4), so every head these writes replace is in their causal past either way.

**Split seals (SY81-SY88)** A change whose body is above §14's 1 MiB is refused by every receiver and by the relay (SY33), so a seal that large could never leave the device: an import of about 2,000 tasks or more, a purge of tens of thousands of rows. Such a seal is made as several changes, each one an ordinary change.

- **SY81 When.** The drafts are coalesced as above. If the body of that one change (the canonical JSON of `{rules, ops}`) is at most the body limit, the seal is that change, byte for byte as before. Otherwise the seal is **split** (SY82-SY86) and makes two or more changes, its **parts**.
- **SY82 Groups.** The drafts are taken in their order in groups. A draft's size is the sum of the canonical JSON sizes of its ops **as they were written**, before SY86's rewriting, with nothing counted between them. A draft above the **part size** (512 KiB) is a group of its own, a **large draft**. The other drafts form runs: a group is closed before the draft that would take the sum of its drafts' sizes above the part size (drafts that are together exactly the part size are one group).
- **SY83 Parts.** A group of ordinary drafts is coalesced by the rules above, among its own drafts only, and is one part. Its coalesced ops are never larger than its drafts were, except by SY86's rewriting, which can put several stamps where a base held one; a group whose body is above the body limit after that is cut into runs as a large draft is, and SY85 and SY86 then treat the group as one large draft whose stamp is its last draft's (every draft of the group is in those runs). A large draft's ops, in their order (SY49), are cut into runs: a run is closed before the op that would take the sum of its ops' sizes above the part size (ops that are together exactly the part size are one run), and an op larger than the part size is a run of its own. **Runs are cut on the ops as they are after SY86's rewriting** (of a large draft and of a group cut for its growth alike), while SY82 measured the drafts as written: a large draft is one whose ops as written are above the part size, whatever the body limit. Each run is one part. **The unit is the op**: one row's `set`, one relation, one position, one purge, one clear is never divided.
- **SY84 Order and identity.** The parts are sealed in the drafts' order, one after the other, with consecutive `dseq`, each with `prev` = the part before it and `deps` per SY35 (so only the first can have any: nothing is delivered between two parts, SY4). They are stored in one atomic write and delivered locally in order. Each part is a change like any other (SY30-SY33, SY47): no field marks it, a receiver, a relay and a device running a build without these rules treat it as they treat every change, and no rules version is needed (§7.14: no op and no projection changes).
- **SY85 Stamps.** A group's part takes its last draft's stamp (SY25). A large draft's first run takes the draft's stamp, and each further run takes a new stamp from the device's clock: SY21 with the clock's own `l` as `pt`, so no clock is read. A part whose stamp by these rules would not be greater than the stamp of the part before it takes a new stamp in the same way. So the stamps grow strictly along the parts, no stamp is issued twice, and a seal is reproducible from the stored drafts and `device.hlc` (a seal that was not written is made again, identically). `device.hlc` is stored with the parts.
- **SY86 Bases and version ids.** Within a group the group's own draft stamps are removed from bases, as above. A base that names a draft of an **earlier** group is replaced by the stamp that draft's version has now: the stamp of its group's part; for a large draft, the stamp of the run that holds the `set` writing text on the row the base is held for, or, when the draft wrote no text on that row (the version is on another row of its lineage, TX1), the stamps of all the draft's runs that hold a text write (TX1 drops a parent stamp that names nothing in the lineage). No draft names its own stamp, so the runs of one large draft name nothing of each other. The same map is the store's map of an editor's held bases. **Cleared marks.** A `clear` whose mark names a draft of the seal is rewritten in the same way, in a seal of one change too (there every draft's version has the change's stamp): the mark becomes the stamp of the part that draft's version is in; for a draft sealed in runs, the run that holds a text write on one of the tasks the mutation cleared that mark on (SP42 clears both tasks of a mark), or, when it wrote text on neither, every run with a text write, one `clear` each (a `clear` of an id no mark has clears nothing, SP41). A mark named in the same group is replaced once the group's stamp is known, one named in a later group as a base is. A cleared task whose id is `split_copy_id(the other cleared task, the mark)` is the mark's unwritten copy: it is named by `split_copy_id` of that task and the new mark. A group whose body this takes above the body limit is cut as SY83 says.
- **SY87 A prefix of the parts is a valid state; nothing is held back.** Each part is a change this device could have sealed without these rules. A group is what the seal timer would have sealed had it fired after the group's last draft: coalescing never has to cross a seal, and the rewritten bases and cleared marks are the ones the diff writes after a seal. A run of a large draft is what the same mutation made in smaller steps would have sealed, with the bases the whole mutation saw, all of which are in the run's causal past. So a device that has delivered the first j parts has delivered an ordinary causally closed set (SY2), exactly as after an exchange that was interrupted part-way (§12.4), and SY1 holds for it. A receiver therefore applies each part when it is ready and never waits for the rest: holding parts until the seal is complete would need a mark on the wire, which a device without these rules could not honour, and would add a state (held, complete, incomplete) that no other rule has. What is lost is the atomicity of one mutation **between devices**; on the authoring device the seal is one atomic write. Concretely, for an import (SY78), whose ops are the `set`s of the imported rows, then relations and positions, then the `purge`s (SY49): between parts a peer shows the imported rows it has beside the rows the import has not yet purged there; a reference to a row that has not arrived is repaired at read time (RP1-RP5); nothing a peer shows in that time is lost by the rest arriving. An edit a peer makes in that time is concurrent with the later parts and merges as any concurrent edit: a purge wins, two texts of one field split (§7.4), plain registers resolve per §5.1.
- **SY88 An op that fits no body.** An op above the **op limit** (the body limit less 64 bytes for the body's frame) cannot be put in any change. A local mutation whose ops hold one is refused with `VALIDATION_FAILED`, "Text is too long.", and nothing is stored; an import (SY78) that holds one is refused whole. The op is refused rather than cut between its registers because a row would then exist on other devices with some of its registers, a state no device writes today. Coalescing cannot make such an op: an unsplit seal's body is under the limit, and in a split seal only groups of at most the part size are coalesced. Only a `set` can be that large (a title or notes of about a megabyte of JSON; every other op holds ids, keys and stamps).
  - **The row.** An update writes the registers it changes, so two writes that each fit (a long title, then long notes) can leave a row whose registers do not fit one op together; an import (SY78), a conversion (SY70) and a materialization (SP26) write every register of a row in one `set`. So the limit is asked of the row as well: a mutation that changes the title or the notes of a row (a new row included) is refused in the same way when the `set` that writes every register of that row as it would be displayed, its texts on the versions it shows, is above the op limit. What the store accepted it can therefore export and import again, and materialize. A write of dates, references and flags is never refused for the row's size. A row that is already above the limit (written by a build without this rule) can have its text edited when the edit does not make the row larger. *(Not covered, each within a few hundred bytes of one megabyte of text in one row: dates and references written later can take a row at the limit above it; a conversion writes the row under another type's registers, a few bytes more or less; a text version another device adds is one more stamp, 37 bytes, in a later materialization's base. The whole-row op of such a row is refused with the same message, and so is an import of a file that holds the row.)*
  - **Changes above the limit that this build still makes.** Two, both from data written without this rule, and both **stay on the device**: every receiver and the relay refuse the change (SY33), every later change of the device waits behind it on its peers (SY2, §21), and the replica itself keeps working and opens again on both backends (a store reads its own stored changes without asking the body limit, which is a rule of receiving). (1) Drafts stored by a build without this rule may hold such an op: it is sealed as a run of its own. (2) The migration seed of a format-1 file with such a row: the row's `set` is a seed change of its own. The migration is not refused: the file is the user's data and must open.
  - *(Not handled: an op that SY86's rewriting makes larger, by 37 bytes for every stamp it adds to a base, so that the op and the body's 20-byte frame are above the body limit, is alone a body above the limit. It needs a text of about a megabyte (an op closer to the op limit than 37 bytes for every added stamp, less 44) saved on a base that names a draft sealed in parts for a row that draft wrote no text on, within one seal.)*
- **With the rest of the spec.** *Compaction and GC (§12.8)*: parts are changes, so acks, the stable frontier, body pruning and checkpoints treat them as such; a checkpoint's own body stays under the limit by `MAX_CUTS`. *Snapshots (§12.7)*: a snapshot is the state and its summary and knows nothing of parts; a snapshot taken between two parts' deliveries covers a prefix, like any other set.
- *The figures are parameters of the store (body limit, part size, op limit), the spec's by default; the tests set small ones so that ordinary histories split.*

### 12.2 The held log

`held` keeps every change this replica has (own and others'), so it can forward them. Pruning is §12.8.

### 12.3 Delivery

For each change received (from any transport, in any order, possibly duplicated):

1. Dedup and validate (SY33).
2. Store it in `held`.
3. If `prev` and all `deps` are delivered, and `rules` is supported:
   - seal the drafts;
   - `Hlc::receive`;
   - apply its ops (§5.1);
   - update the chain index, the tip and `vv`;
   - repeat for buffered changes that became ready.

Write once per batch and emit one `Sync` event. Fork checks (SY40) run here.

### 12.4 Summaries and the exchange (anti-entropy)

- A summary = per device, the tips `[dseq, cid]` of the held chains (the delivered tips are a separate field, used for snapshots). Only changes whose whole `prev` chain is held count. A change held beyond a gap (it arrived before its predecessor) is not advertised: a peer computes the `prev`-closure of a tip with **its own** headers, so advertising a tip past a gap would make the peer skip the missing change, and if that peer is the only holder it never arrives.
- Given a peer's summary `R`, a replica sends every held change of device `D` that is not in the `prev`-closure of `R[D]`, in `(device, dseq)` order. The receiver does the same in the other direction. Both sides end with the union. Exchanges are idempotent, so retries and duplicates are harmless.
- An exchange that is interrupted part-way leaves a valid, causally closed delivered set on each side (SY2). That is the "partial delivery" case of §19.

### 12.5 Transports (the contract)

A transport provides: `summary()`, `send(changes)`, `fetch(missing for my summary)`, optionally `snapshot` get and put, and an optional "something changed" notification. It never orders, merges or rejects (beyond SY33).

| Transport | In the first version? | Shape |
|---|---|---|
| **Relay** | yes | HTTPS store-and-forward; WebSocket pokes |
| **Shared folder** (Syncthing, iCloud Drive, Dropbox) | no; must remain possible | `<folder>/stow/<device id>/<first dseq>-<last dseq>.jsonl` segment files of envelopes, written under a temporary name and renamed, never modified after. Each device writes **only its own directory**, which holds its own changes and the changes it forwards for others (deduplicated by `cid` on reading). A reader lists every directory and reads the segments its summary lacks. The segments are the summary; no shared mutable file exists, so the sync tool can never produce a conflicted copy |
| **LAN direct** | no; must remain possible | The same summary / send / fetch messages over a mutually authenticated channel (pairing keys, not designed here) |

Nothing in §3-§12 assumes a server: the relay is one implementation of this contract.

### 12.7 Snapshots

A snapshot = `{covers: delivered summary, state: the replica's state plus chains' vv, enc, body}`. Joining it into a replica (§3.4) gives the state of the union.

- Used to bootstrap a device, and to serve a peer that needs changes this replica has pruned.
- After joining, the covered changes count as delivered even though they are not held. Such a replica forwards the snapshot, not the changes.

### 12.8 Garbage collection without a central server

| What | When it may go | Effect on merged state |
|---|---|---|
| Held change bodies (local) | when every member's known `vv` (from its latest delivered change) covers it, **and** the configured relay's summary has it. With no transport ever configured: after 30 days | none: the state already has them. A peer that needs them gets a snapshot |
| Text versions | below a delivered checkpoint's cut (GC-1, GC-2) | none for versions at or above the cut; conservative splits for stale late arrivals (GC-3) |
| Tombstones, cleared marks, hellos, retires, checkpoints | never | — |
| Chain index below a checkpoint | after the checkpoint | fork detection below it becomes impossible (accepted) |

- **When to write a checkpoint**: a member writes one when the stable frontier (pointwise minimum of members' `vv`, Baquero et al.'s `low`) has passed more than 500 text versions not yet below any cut, at most once a day. One device with no transport is the only member, so its frontier is its own and it can collapse right away.
- **Acks**: stability needs every member to *write* something after `s`. A member that only reads seals an empty change (an ack) at most once a day, when its delivered set gained changes with ops and it wrote nothing since. Acks have no ops and trigger no acks.
- **Retirement** (SY46) is how a lost device stops holding everything back.
- The relay never collapses anything (it cannot read bodies).
- As built:
  - **Held bodies**: "every member's known `vv`" includes this device's own latest change: a change it has written nothing after keeps its body. Without that, two devices pruned each other's acks before answering them, then counted the body-less change as "may have ops" and acked again, forever (found by the end-to-end test). The relay condition is "the relay's summary from the exchange that just ended covers it"; with a relay configured but its summary unknown (offline), nothing is pruned. With no relay, 30 days after the change's stamp.
  - **Acks** as specified; a change known only through a snapshot (no body here) counts as having ops.
  - **Where and when**: ack, then checkpoint, then prune, one file write when anything changed, on the store's own thread (never the UI thread). The sync thread calls it after every completed exchange with the relay's summary, and with no relay at start and every 6 hours.
  - **The relay's half**: at most once a day, when the relay stores more than 3 times this replica's file size, the device uploads its snapshot and asks the relay to drop the bodies under its stable frontier (Baquero et al.'s `low`, §12.8, as a summary) that the snapshot covers, naming the older snapshots its new one covers. The ratio matters: a snapshot is about the size of the state (base64 of the canonical state), so on a log of creations only it is larger than the log it replaces (measured: 1.69 MB of changes against a 3 MB snapshot for 2 000 created tasks). *("Stores" counts the relay's change envelopes only, not the listed snapshots, and nothing is uploaded while the stable frontier is the one the last relay compaction named. Counting snapshots looped: two snapshots are about 2.7 times the file, so every check uploaded another, whose join on the other device looked like changes with ops (a body known only through a snapshot), which caused an ack, and so on, about once per exchange in the end-to-end test and once a day per device with the real intervals. Also `missing_for`: a peer tip not known here cannot be walked, so before pulling it every change of that chain looked missing, and a device with pruned bodies uploaded a full snapshot at nearly every exchange that followed another device's push. Against the relay (`Replica::missing_for_relay`), a change without a body no longer asks for a snapshot when the relay has a later change of the same device that is unknown here; it was pruned only once the relay covered it, the relay's summary is gap-closed and keeps every header, and the next exchange, which knows the tip, decides exactly. `missing_for` stays exact for direct peers, whose summaries count buffered changes, and for P5.)*
  - **Not done**: chain-index truncation. The causal test SY37 of a dot in a register head needs that change's header, and the file keeps every delivered header (about 150 bytes each, so about 30 KB a day at §4.4's 200 changes). Truncating needs a compact base frontier per chain below which `in_past` is answered by `dseq` alone; left for later.

- **Paged compaction** *(vectors `gc05`, `gc06`)*. The compaction above is one call; at 10,000 tasks with a backlog that call was about 1 s (3.8 s at 50,000), over the store's 50 ms stall budget. A compaction is now a **pass** of calls of bounded size; each call does the next part and says whether more remains, and the host calls again, between other work, until it does not.
  - **The bound.** One call spends at most a fixed number of units (default 250): reading a candidate row of the scan below costs 1, pruning (or counting) a body 1, writing a cut 8. So a call reads at most 250 candidate rows, or writes one checkpoint of at most 31 cuts, or drops at most 250 bodies (a chunk of cuts is never split to fit the rest of a call: it waits for a call of its own). A chunk is charged its 8 units a cut also when, judged again (below), it comes back empty, and judged again it writes at most its own size.
  - **The order.** (1) *Start*, the first call of a pass: seal the drafts, an ack when due (§12.8, Acks), the checkpoint due when this device's last one is older than the interval. (2) *Scan*: the candidate rows, the rows with a text field holding two or more versions, in entity-key order `(t, id)`, a page at a time with a cursor; each is judged by GC-1 exactly as before (the lineage rows are read and give no cut); nothing is written. The pages' cuts arrive in sorted order and only the first `MAX_CUTS` (4,000) are kept; the scan ends at the last candidate, or as soon as `MAX_CUTS` are held and they make at least the threshold absent, and then, when there is one and the threshold is met, those cuts are to be written. (3) *Write*: those cuts in their sorted order, in chunks of `units / 8` (31), each chunk one `checkpoint` change. (4) *Prune*: when the relay's summary is given or no relay is configured, the prunable bodies (the rule above) in log-key order `(device, dseq, cid)`, a page at a time with a cursor; with a prune minimum above 1 they are counted first, in pages, until the minimum is reached.
  - **Why the result after all pages is the unpaged result.** The scan writes nothing, and a row's cuts depend only on the state, not on the other rows, so the pages partition the unpaged cut computation: their union, sorted, is the same list with the same absent count, and the same first `MAX_CUTS` are written. Delivering a checkpoint collapses only the registers its cuts name, each by its own cut (§7.16), and all the cuts were computed before the first chunk was delivered, as the unpaged call computes them before its one checkpoint; so k chunks leave every register, every text version, every tombstone and every row exactly as one checkpoint of the same cuts. Whether a body may go does not depend on another body being held, so the pages of bodies are the unpaged set. With the same `pt` and nothing else in between: when the cuts fit one chunk, the state, the log and the summaries are byte for byte the unpaged call's; when they do not, the registers, versions and rows are, the same cuts are in k checkpoint changes instead of one (so the log holds k − 1 more changes, and those may lose their bodies in the same pass, being in the past of the last), and nothing else differs. Every checkpoint chunk is an ordinary change, so replicas at different points of their passes converge as for any changes (P1, P11).
  - **Calls in between.** A pass keeps a mark of the sealed replica (device, tip, `next_dseq`, a count that grows with every delivery). If it moved since the pass's previous call (a seal, a delivery, a join, a rotation; not the pass's own checkpoints), the scanned cuts may be stale: from then on each chunk's rows are judged again on the state of the call that writes it, so every checkpoint is valid for the state it is written on (a pass that started again on every move would never end while the user types). Rows that changed after their scan wait for the next pass; cuts a chunk's rows give beyond its size go back in front of the cursor and are judged again with the next chunk. Before a chunk is written the drafts are sealed (SY4), which counts as such a move. The prune phase judges each page on the state of its own call, so it continues. A pass is in memory only; after the process restarts the next pass begins anew (the device's last checkpoint may then be recent, and the rest of a backlog waits for the interval, as the cuts beyond `MAX_CUTS` always did).
  - The unpaged compaction remains (the reference the properties compare a pass with); an unbounded budget makes a pass one call that does the same.

---

## 13. Relay server

### 13.1 Role

An always-on peer for one account. It stores every change it is given (keyed by `cid`, indexed by `(device, dseq)`) and returns what a caller's summary lacks. It never parses `body`, never orders, never refuses a well-formed change, and its loss loses nothing that a device holds.

### 13.2 Endpoints (JSON over HTTPS; plain HTTP only for LAN hosts)

Every JSON response carries `server_time` (used by §17). Responses to an authenticated caller, and a successful `POST /v1/devices`, also carry `relay_id` (a random id made at first start, for display only); the unauthenticated `status`, `/healthz` and errors carry `server_time` only. Errors are `{error: {code, message}, server_time}` with HTTP 400 `BAD_REQUEST`, 400 `SHA256_MISMATCH` (a snapshot's `sha256` does not match its `body`), 401 `AUTH`, 403 `PAIRING_INVALID`, 403 `NOT_THIS_DEVICE`, 404 `NOT_FOUND`, 413 `PAYLOAD_TOO_LARGE`, 426 `HTTPS_REQUIRED`, 429 `RATE_LIMITED`, 500 `INTERNAL`. The sign-in routes of relay-do add their own (below, "Sign-in"). Every error carries that envelope; the Rust relay still answers a wrong method (405) and a path id that is not an integer (400) without the JSON body, a known deviation the client never meets because it sends neither.

| Method and path | Request | Response | Errors |
|---|---|---|---|
| `POST /v1/devices` | `{pairing_code, device_id, name, client_version?}` | `{device_token, token_id, account_id, relay_id}`; `token_id` (an integer) names the token in the device list and in `DELETE /v1/devices/{token id}`, and the client requires it | `BAD_REQUEST`, `PAIRING_INVALID`, `RATE_LIMITED` |
| `GET /v1/status` | - | `{server_time, relay_id, limits, min_client, usage_bytes, quota_bytes, quota_warning}` (also without auth: only `server_time`, as the health check) | `AUTH` |
| `GET /v1/summary` | - | `{chains: [[device, dseq, cid], …tips], snapshots: [{id, covers, enc, size, sha256, by, created_at}]}` | `AUTH` |
| `POST /v1/pull` | `{have: [[device, dseq, cid], …], page: token or null, limit ≤ 1000}` | `{changes: [envelope], page: token or null}` ≤ 8 MiB per page, in `(device, dseq, cid)` order (paging only, no meaning) | `AUTH` |
| `POST /v1/push` | `{changes: [envelope]}` ≤ 200, ≤ 4 MiB | `{results: [{cid, status: "stored" or "duplicate" or "rejected", error?}]}` | per change: `BAD_ENVELOPE`, `CID_MISMATCH`, `TOO_LARGE`; whole request: `AUTH`, `RATE_LIMITED`, `PAYLOAD_TOO_LARGE` |
| `PUT /v1/snapshots`, `GET /v1/snapshots/{id}` | `{covers, enc, body, sha256}` ≤ 64 MiB | `{id, status: "stored" or "duplicate"}`; the snapshot `{id, covers, enc, body, sha256, size, by, created_at}` | `BAD_REQUEST`, `SHA256_MISMATCH`, `PAYLOAD_TOO_LARGE`; `NOT_FOUND` |
| `GET /v1/ws` | WebSocket, `Authorization` header | `{"type":"poke"}` after another device stored something (a push with at least one new change, or a new snapshot); ping 30 s; closed after 90 s silent. The client sends the text `ping` every 30 s (a relay may answer `pong`; the client ignores it) and reconnects when nothing at all, a protocol ping included, arrived for 75 s | `AUTH` (before the upgrade) |
| `POST /v1/state-hash` (optional) | `{covers_sha256, state_sha256}` | `{mismatch: bool}` against other devices' posts with the same `covers_sha256` | |
| `GET /v1/devices`, `DELETE /v1/devices/{token id}` | - | `{devices: [{token_id, device_id, name, client_version, created_at, last_seen_at, revoked_at, current}]}`; revoke: a token revokes only itself (Disconnect), `{revoked: true}` | `AUTH`; 403 `NOT_THIS_DEVICE` for any other id, known or not (never a 401, which the client reads as its own revocation); another device is removed by the operator (`/v1/admin/devices/{token id}`) or, on relay-do, by the gated `POST /v1/account/remove-device` |
| `GET /v1/auth/google/start`, `GET /v1/auth/google/callback`, `POST /v1/login`, `POST /v1/account/remove-device`, `POST /v1/account/delete`, `GET /v1/account/deletions/{receipt}` *(relay-do only)* | below, "Sign-in" | | the Rust relay answers 404 |
| `GET /healthz` | - | `{ok, server_time}` after a database read; no auth (the container health check) | |
| `POST /v1/admin/pairing-codes`, `GET /v1/admin/devices`, `DELETE /v1/admin/devices/{token id}` | admin token | `{code, expires_at}`; the device list; revoke | `AUTH` |

- The pull computes, per device `D` it holds: changes not in the `prev`-closure of the caller's `have` tips for `D`. That is set difference only, and it works across forks.
- The relay needs no epoch, no `CURSOR_AHEAD` and no reseed. A relay restored from an older backup reports a smaller summary, and devices push what it lacks (§15.4).
- The WebSocket only notifies. Data moves over HTTP (one data path to test).
- The Rust relay (`crates/relay`):
  - **`v`**: the relay stores only `v: 1` envelopes (`BAD_ENVELOPE` otherwise). It cannot check the `cid` of an envelope version it does not know, so §16's "hold and forward unknown `v`" applies to replicas, not to the relay; a new `v` needs a relay upgrade (and a `min_client` bump).
  - **Pull paging**: the page token is the last returned `(device, dseq, cid)` (`"<device>:<dseq>:<cid>"`); the next page continues strictly after it. A change stored meanwhile with a smaller key is not in this pull and comes at the next exchange (anti-entropy is idempotent). `limit` above 1000 is clamped; a page holds at most 8 MiB of envelopes but always at least one.
  - **Out-of-order chains**: a change whose `prev` is not stored is stored and returned by `pull`, but not advertised in `summary` (the §12.4 gap rule). *(A stored snapshot's `covers` tips anchor a chain: what lies below them reaches a peer through the snapshot, which the exchange joins before it pulls, so it is not a gap. Without the anchors, a device whose first changes were pruned before it ever paired, so that only its snapshot carries them, never had its chain advertised, and no device could see the relay holding its changes.)*
  - **`POST /v1/compact`**: `{snapshot: id, upto: [[device, dseq, cid], …], supersedes?: [id, …]}` → `{pruned, pruned_bytes, snapshots_dropped, stored, known}`; 404 for an unknown snapshot. The relay drops the envelopes of the changes in both the snapshot's `covers` closure and `upto`'s, keeping their headers (`pruned_changes`, §13.5), so summaries and pulls stay exact; `pull` never sends a pruned change (the caller joins the snapshot). It also drops the snapshots the caller names in `supersedes` and those whose every `covers` tip it can see inside the new snapshot's closure (its own headers may be missing for changes a device pruned before pushing them). Nothing else is ever deleted.
  - **Push**: per-change results in request order; the same `cid` twice in one request is `stored` then `duplicate`. Over 200 changes or over 4 MiB is a whole-request 413 (a body up to 8 MiB over the limit is read and discarded first, so the client gets the 413 instead of a broken pipe; only the first `limit` bytes are ever buffered).
  - **Snapshots**: `sha256` is the hex SHA-256 of the `body` string's UTF-8 bytes (the relay never decodes the body); an identical `{covers, sha256}` returns the existing id with `status: "duplicate"`.
  - **WebSocket**: authenticated before the upgrade; closed on revocation, when the same token opens a newer connection (one per device), after `ws_idle` without any frame from the client, and at shutdown. A dropped event (broadcast lag) re-checks the token, then sends a poke. The text `ping` from a client is answered with the text `pong` and counts as a frame from it; the relay sends no other text but the poke. This is the heartbeat the Durable Objects relay (relay-do) answers too, which cannot send protocol pings; the client sends the text `ping` every 30 s, ignores `pong`, and reconnects after 75 s in which nothing arrived. Client frames and messages are limited to 64 KiB (the client sends only pongs, the text `ping` and its close); a larger one closes the connection.
  - **LAN rule**: with `STOW_RELAY_PLAIN_HTTP=lan` (the default) a request whose `Host` is not loopback, RFC 1918, 100.64.0.0/10, link-local, IPv6 ULA / link-local, `localhost` or `*.local` is refused with 426 `HTTPS_REQUIRED`, unless `X-Forwarded-Proto: https` says a TLS proxy terminated it. The client applies the same rule before it sends its token: `stow_engine::lan::plain_http_allowed` (the relay re-exports it), checked when the relay URL is parsed, so a refused URL sends nothing at all. 100.64.0.0/10 is included for VPNs that use it. On the relay this is a tripwire against an accidental internet exposure, **not** an access control: `Host` and `X-Forwarded-Proto` are set by the caller.
  - **Conformance**: `crates/relay-conformance/` is the black-box suite every relay implementation passes, over a base URL; its README lists which values are contract and which are one relay's choice (ids are integers but their values are not; a device token is an opaque string of 1-256 characters; a page token is an opaque string). The Rust relay's test-only limit overrides (`STOW_RELAY_TEST_*`, loopback only) are listed in `crates/relay/README.md`.

#### Sign-in (relay-do only)

Sign-in with Google belongs to another relay implementation, relay-do (on Cloudflare Durable Objects), which is not published. **The Rust relay in this repository has no sign-in: it answers 404 on every route below.** The routes are described here only as far as the conformance suite tests them (`crates/relay-conformance/tests/login.rs`, capability `login`). Sign-in yields the ordinary device token of the account's space; Google is reached once per sign-in and never during sync. Sign-up is closed: only an identity on the relay's allowlist signs in. Linking a second identity to an account is not built.

| Method and path | Request | Response | Errors |
|---|---|---|---|
| `GET /v1/auth/google/start?c&a&p` | `c`: the app's PKCE challenge; `a`: the app's state; `p`: `login` (default) or `manage` | 302 to Google's authorization endpoint | 400 for a malformed `c`, `a` or `p` |
| `GET /v1/auth/google/callback?state&code` (or `?state&error`) | Google's redirect | when Google's answer checks out and the address is on the allowlist, a login code; 302 to `stow-auth://signed-in?code&a&email` | 302 to `stow-auth://signed-in?error&a` with `CANCELLED` (the person cancelled at Google), `LOGIN_FAILED` (the exchange or a claim failed, an unverified address), `SIGNUP_CLOSED` (not on the allowlist), `NO_ACCOUNT` (`manage` for a subject with no account), `ACCOUNT_DELETING`, `RATE_LIMITED`, `UNAVAILABLE` |
| `POST /v1/login` | `{login_code, verifier, device_id, name, client_version?}` (at most 4 KiB) | `{device_token, token_id, account_id, space, new_account, received_data, relay_id}`: a new account and space at the first login of a subject, the account's space after; `received_data`: whether the space ever stored a change or a snapshot (the client's upload prompt) | 400 `BAD_REQUEST` (the device fields as for pairing; the verifier 43 to 128 unreserved characters); 413; 403 `LOGIN_INVALID` (forged, expired, unknown, spent, another verifier, a `manage` code, a code reserved by another device); 403 `ACCOUNT_DELETING`, 403 `SIGNUP_CLOSED`; 429 `RATE_LIMITED` (new spaces per day); 410 `SPACE_DELETED` (a login racing its account's deletion) |
| `POST /v1/account/remove-device` | bearer: a device of the space; `{login_code, verifier, token_id}` with a `manage` code | revokes `token_id` in the bearer's space, closes its sockets; `{revoked: true, relay_id}` | 401 `AUTH` (the bearer); 400, 413; 403 `LOGIN_INVALID`, `NOT_A_MEMBER` (the code's account has no membership in the bearer's space), `ACCOUNT_DELETING`; 404 `NOT_FOUND` (no such token in the space; the code is spent) |
| `POST /v1/account/delete` | bearer: a device of the space; `{login_code, verifier}` with a `manage` code | `{deletion: {id, state: "pending" or "done", started_at, done_at}}`; `id` is a receipt (36 symbols) | as remove-device, without `NOT_FOUND` |
| `GET /v1/account/deletions/{receipt}` | no token | `{deletion: {id, state, started_at, done_at}}` | 404 `NOT_FOUND` (a forged receipt is refused by its MAC, reaching nothing) |

- **Login codes** use the pairing alphabet and carry a MAC, so a forged code is refused; they live 60 s and are spent by their first use. A code is compared ignoring case, spaces and dashes.
- **Retrying a login.** A login that failed after its code was reserved for this device is retried with the same code by the same device and gets the same space and the same token; another device cannot take a reserved code.
- **Gated routes** need a fresh `manage` code (the person signs in again) of an account that has a membership in the bearer's space, and the bearer's token itself. The code is spent by the check.
- **Account deletion.** The account's sign-ins are refused from the start of the deletion. The space is wiped and every socket closed (4001). A wiped space refuses everything: its tokens are 401, its pairing codes (operator ones included) 403, and nothing recreates it. A later sign-in of the same Google account is a new account with a new space.
- The operator's offline pairing codes keep working unchanged and are the recovery path.

### 13.3 Authentication in the personal phase

- One row in `accounts`. `stow-relay pair` (server CLI; it writes the SQLite file directly, so it works while the relay runs, e.g. `docker exec`) prints a one-time 8-character code, valid 10 minutes. `POST /v1/admin/pairing-codes` does the same over HTTP with the **admin token**, a bootstrap secret read from `STOW_RELAY_ADMIN_TOKEN_FILE` (default `<data>/admin-token`, created mode 0600 at first start). The admin token is accepted only on `/v1/admin/*`; a device token never is. Codes use a 32-symbol alphabet without 0/O/1/I and are compared ignoring case, spaces and dashes; pairing attempts are rate limited globally (burst 10, 1/s), since the caller has no token yet; a relay that serves several spaces may keep one bucket per space, shared by every caller of it. The app's Sync settings take the URL and the code. `POST /v1/devices` returns a 32-byte random token (base64url). The relay stores SHA-256 of the token with the claimed `device_id` and name (for the device list).
- The client keeps the token in the OS keychain: macOS / iOS Keychain; on Android, a Keystore-wrapped key encrypting it in app-private storage. Never in `stow.json`. *(The desktop keeps it in a file beside the data file instead, `<data file>.sync-token`, mode 0600, written through a 0600 temporary file and a rename; a wider mode found on reading is reset to 0600. Still never in `stow.json`, so exports and copies of the data file carry no secret. The Keychain needs native code and is left for later; a copied data file plus its token file is a clone, handled by SY40-SY43.)*
- `Authorization: Bearer <token>` on every request. **Any** authenticated device of the account may push changes of **any** device (forwarding: a phone that synced with a laptop over LAN can hand the laptop's changes to the relay). The relay checks that `cid` matches the envelope, not who wrote it. Within one person's devices that is the trust model. The product phase adds per-device signing keys in the envelope (§16).
- Revoking a token (`DELETE`) cuts relay access only. A device token revokes only itself (Disconnect); another device's token is revoked by the operator, or on relay-do by the gated route (above, "Sign-in"). Removing a device from the data's membership is the `retire` op. The UI's "Remove device" does both.
- Path to accounts: everything is already scoped by `account_id`. On relay-do, sign-in with Google (above, "Sign-in") issues the same tokens; the pairing code stays as the operator's path.

### 13.4 Validation (the relay never reads `body`)

- Envelope shape and types.
- `v` known.
- `cid` = SY32 over the envelope.
- `enc` is 1-32 printable ASCII.
- `body` ≤ 1 MiB decoded.
- `deps` ≤ 64 entries.
- 20 requests/s per token (burst 50); a soft quota of 1 GiB per account (a warning in `status`; the value is the Rust relay's, another relay may choose its own).
- No clock check: deciding which stamps are acceptable would be a merge decision, and other transports could not make it (§17).

### 13.5 Storage schema (SQLite, WAL)

```sql
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);            -- relay_id, schema_version
CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT, created_at TEXT NOT NULL);
CREATE TABLE tokens (id INTEGER PRIMARY KEY, token_sha256 BLOB NOT NULL UNIQUE,   -- id = the {token id} of DELETE
  account_id INTEGER NOT NULL REFERENCES accounts(id),
  device_id TEXT NOT NULL, name TEXT NOT NULL, client_version TEXT,
  created_at TEXT NOT NULL, last_seen_at TEXT, revoked_at TEXT);
CREATE TABLE pairing_codes (code_sha256 BLOB PRIMARY KEY, account_id INTEGER NOT NULL, expires_at TEXT NOT NULL);
CREATE TABLE changes (account_id INTEGER NOT NULL, cid TEXT NOT NULL, device_id TEXT NOT NULL,
  dseq INTEGER NOT NULL, prev TEXT, envelope BLOB NOT NULL, received_at TEXT NOT NULL,
  PRIMARY KEY (account_id, cid));
CREATE INDEX changes_by_chain ON changes (account_id, device_id, dseq);
CREATE TABLE snapshots (id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL, uploaded_by TEXT NOT NULL,
  covers TEXT NOT NULL, enc TEXT NOT NULL, body BLOB NOT NULL, sha256 BLOB NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE state_hashes (account_id INTEGER, device_id TEXT, covers_sha256 BLOB, state_sha256 BLOB, at TEXT,
  PRIMARY KEY (account_id, device_id));
```

- Schema 1 deletes nothing. Schema 2 adds `CREATE TABLE pruned_changes (account_id INTEGER NOT NULL, cid TEXT NOT NULL, device_id TEXT NOT NULL, dseq INTEGER NOT NULL, prev TEXT, snapshot_id INTEGER NOT NULL, pruned_at TEXT NOT NULL, PRIMARY KEY (account_id, cid))`: `POST /v1/compact` moves a change's header there and deletes its envelope, and deletes superseded snapshots. A schema-1 database is migrated in place at open, in one transaction (the table, `meta.schema_version` and `user_version` 2); `crates/relay/tests/compaction.rs` migrates a schema-1 file written with schema 1's DDL and checks the token, relay id, summary and pulls survive. SQLite reuses the freed pages; the file shrinks at the next `VACUUM`, and the backups (`VACUUM INTO`) are compact at once.
- The relay may drop a snapshot whose `covers` is inside another snapshot's `covers` (a `prev`-closure check). That is storage housekeeping, not merging.
- Growth: about 200 changes a day of about 1 KiB each is about 70 MiB a year. This is an assumption.

---

## 14. Limits

| Limit | Value |
|---|---|
| change body | ≤ 1 MiB decoded; a seal above it is split (SY81) |
| part of a split seal | filled to 512 KiB of ops (SY82, SY83) |
| one op | ≤ 1 MiB less 64 bytes of canonical JSON, enforced by the store at the mutation (SY88: `VALIDATION_FAILED`, "Text is too long.") |
| one row, written whole | the same figure for the `set` of every register of a row whose title or notes a mutation changes (SY88, the row) |
| `deps` | ≤ 64 entries |
| push batch | ≤ 200 changes, ≤ 4 MiB |
| pull page | ≤ 1000 changes, ≤ 8 MiB |
| snapshot | ≤ 64 MiB |
| receive clock bound | pt + 10 min (`MAX_AHEAD_MS`) |
| seal window | 2 s quiet, 10 s max |
| rate | 20 req/s per token, burst 50 |
| WebSocket | 1 per device; ping 30 s; idle close 90 s; the text `ping` answered with the text `pong` |

---

## 15. Joining, first sync, recovery

### 15.1 The first device

Nothing special. Its file already holds `hello`, the seed and its edits. Configuring the relay pairs, then pushes everything the relay's (empty) summary lacks. If held bodies were pruned (§12.8), it pushes a snapshot plus the held tail.

### 15.2 A new device with no local data

Pair, then fetch the latest snapshot whose `covers` dominates the others (or none), then pull everything after it, deliver, and seal `hello` once caught up. Writing `hello` after catching up keeps GC sound (GC-3 covers the rest). *(As built, "seal `hello` once caught up" does not apply as written: every format-2 file already has `hello` as its change 1, so a new device's `hello` precedes its catch-up.)*

### 15.3 A device with existing local data

Its data is just more changes, under its own device id. The result is the union, and the rules give a deterministic outcome:

- rows with different ids are united;
- the same id (the same import on both) merges register by register;
- equal texts give no split;
- different texts with no common version give base `""`, so a split for each task that differs. Nothing is lost.

### 15.4 Relay lost, replaced or restored from an older backup

No procedure. The relay's summary is smaller, and every device pushes what it lacks at its next exchange. The divergence check (§13.2) restarts with the new data.

### 15.5 A device restored from backup, cloned, or retired and returning

- Restored or cloned: SY41-SY43. Adopt its own later changes if it has written nothing since; otherwise keep both branches and rotate its id.
- A retired device that returns: its held changes are still pushed and delivered (SY46). It draws a new id, seals `hello`, and continues as that device.

---

## 16. Format and schema evolution

Four independent version numbers:

1. File `format_version` (FS4).
2. Body `rules` (SY80): held, not delivered.
3. Envelope `v`: a device that does not know `v` holds and forwards the change but does not deliver it.
4. Relay API `/v1/` plus `min_client`.

- Adding a register is backwards compatible: old readers keep it in `x` as an `lww` and write it back in snapshots (SY48).
- Changing a register's meaning, the TX/SP definitions, the diff3 pin, or the projections needs a new `rules`.
- Product phase:
  - per-device Ed25519 keys in the envelope (`sig`, covered by a new `v`), so that forwarded changes can be authenticated by any peer;
  - `enc: aead-v1+json-v1` with a key shared by the person's devices.

  Neither changes a merge rule.

---

## 17. Clock skew without a server

There is no server to refuse a far-future stamp, and no peer may refuse one either: refusing would make sets differ, and replicas would diverge. Instead, four layers:

1. **Generation correction.** A device estimates its clock offset from every `server_time` (relay) and from the `now` exchanged in LAN and folder handshakes (median of the last 5). If `|offset| > 2 min`, its injected `Clock` returns `now + offset`: a wrapper around the injected `Clock`, read once per mutation. That covers HLC `pt`, `updated_at` and `completed_at`. A device that has never synced uses its own clock. *(A sample more than 24 h off is dropped and logged, and a stored `clock_offset_ms` beyond 24 h is not used. Without the bound a broken or hostile relay could move this device's HLC, and with it every later local stamp, arbitrarily far ahead for good. Within the bound the damage lasts at most a day. The 24 h figure is a choice, not derived.)*
2. **Receive bound.** A remote stamp more than 10 min ahead of `pt` advances the local clock only to `(pt + 10 min, 0)`. A bad clock therefore does not drag every device's HLC into the future.
3. **Causal registers** (§5.1). A causally later write always replaces what it saw, whatever the stamps, so the bound cannot make a newer edit lose to an older far-future one. `updated_at` (`max`) follows the same rule, so a stray "2099" is replaced by the next edit made after it was seen.
4. **What remains.** A far-future stamp wins over truly **concurrent** writes: edits made on other devices before they received it. For text it only decides which side is the original (SP6); no text is lost. This is the irreducible cost of having no trusted clock. §19 includes skewed and jumping clocks.

Behind clocks need nothing: HLC lifts `l` on receive. The 16-bit counter overflows into `l`.

---

## 19. Test plan

### 19.1 Pure vectors (`conformance/pure/`)

- `hlcLocal`, `hlcReceive` (including the receive bound and overflow on receive), `hlcCompare`.
- `fracBetween`, `fracNBetween`: `a0`, `a1`, `Zz`, `a1V`, **`fracNBetween(a0, a1, 2) = [a0G, a0V]`** (confirmed in `conformance/frac-rocicorp-4.0.0.json`), `a >= b` errors.
- `reorderKeep` (FK-3, duplicate keys).
- `diff3Merge`, plus symmetry of clean merges.
- `cid` of fixed envelopes; `splitId` / `splitItemId`.
- `textMerged` (TX5 with 3-5 heads, fold order), `textBase` (TX4, including MCA sets of size 2 and empty), `textPartition` (SP2-SP5: side roots, absorption, branches sharing a root).

### 19.2 Merge vectors (`conformance/sync/*.json`)

```jsonc
{
  "name": "sp10-redirect-unaware-device-continues",
  "rules": ["SP21", "SP6"],
  "initial": { /* format-2 state delivered to all replicas */ },
  "replicas": { "A": { "device": "aaaaaaaaaaaaaaaa", "clock": ["2026-11-15T10:00:01.000Z", "…"], "ids": ["a1"] },
                "B": { "device": "bbbbbbbbbbbbbbbb", "clock": ["…"], "ids": [] },
                "C": { "device": "cccccccccccccccc", "clock": ["…"], "ids": [] } },
  "steps": [
    { "on": "A", "op": "updateTask", "input": { "id": "t", "title": "A's title" }, "expect": { "ok": {} } },
    { "on": "B", "op": "updateTask", "input": { "id": "t", "title": "B's title" }, "expect": { "ok": {} } },
    { "seal": ["A", "B"] },
    { "deliver": { "from": "B", "to": "C", "changes": [1] } },     // partial: only B's first sealed change
    { "deliver": { "from": "A", "to": "C", "changes": "all", "order": "reverse" } },   // out of causal order: buffered
    { "on": "C", "op": "listView", "input": { "view": "inbox" }, "expect": { "ok": [ "…" ] } },
    { "snapshot": { "from": "C", "to": "A" } },
    { "inject": { "envelope": { /* a raw change, e.g. rules 99, a fork, a far-future stamp */ } }, "to": "A" },
    { "exchange_all": true }                                         // summaries until quiet
  ],
  "final": { "converged": true, "state": { /* canonical */ }, "projection": { /* optional per replica */ } }
}
```

Checks: clock and id values are all used; every replica's canonical state equals `final.state`; when `converged`, all replicas' states and projections are equal.

The table below is the plan the vectors were written from. `conformance/README.md` lists the vectors as they are: some were added later (`sy21`-`sy26`, `sp17`-`sp21`, `gc04`-`gc06`), `sp16` is named `sp16-absorb`, and the vectors that need a store (`sy09`, `sy11`, `sy12`, `sy18`, and steps such as `listView` above) are not in this repository.

| Name | Covers |
|---|---|
| `sy01`-`sy04` | different registers; concurrent same register by HLC and the device tie-break; BK1 group; tags add / remove |
| `sy05-causal-lww-beats-future-stamp` | a far-future write, then a causally later normal write that wins; a concurrent normal write that loses |
| `sy06`-`sy09` | trash vs edit; purge wins (both causal orders and concurrent); RP1-RP4 at read time, with a later real move |
| `sy10`-`sy12` | rollover display on two days; settings local; import / reset everywhere, with tombstoned-id remap |
| `sy13`-`sy14` | unknown register kept; `rules: 99` held, its dependants held, own work continues |
| `sy15`-`sy16` | conversion retarget for concurrent notes (merge and divider) and title; section conversion |
| `sy17-two-purges-successors` | SY63 |
| `sy18-drafts-seal` | coalescing; gap-free `dseq`; seal before delivery |
| `sy19-fork-restore` | restore without writing (adopt); restore with writing (two branches, rotation, retire); stamp collision |
| `sy20-dedup-and-buffer` | duplicates, reverse order, missing deps, then arrival |
| `sp01`-`sp05` | title split; notes clean merge; false conflict; overlap split; title + notes one copy |
| `sp06-three-heads-fold` | three concurrent notes heads: absorption of a clean one, a copy for the conflicting one, fixed fold order |
| `sp07-winner-by-side-root` | multi-edit sides: the winner by first divergent edit; no flip as the losing side keeps typing |
| `sp08-split-vs-delete-unaware` | an unaware device's delete reaches the unwritten copy; a materialized copy stays |
| `sp09-split-vs-purge` | purge before / concurrent: an unwritten copy vanishes, a materialized one survives with a purged-partner mark |
| `sp10-redirect-unaware-device-continues` | SP21 over several saves |
| `sp11-nested-splits` | a conflict inside a copy |
| `sp12-copy-overlay-and-materialize` | follows the original until written; concurrent materialization by two devices |
| `sp13-copy-order-in-lists` | SP25 in Inbox, Today, Upcoming, Logbook, project, Trash |
| `sp14-copy-checklist-tags` | derived item ids; overlay of items and tags |
| `sp15-marks` | clears by each operation; reorder does not clear; unseen marks cannot be cleared; a new conflict shows again |
| `sp16-absorb-and-restructure` | §7.15 cases 2 and 4: nothing lost, duplication allowed |
| `sp21-shared-stamp-handed-branch` *(rules 4)* | TX1's shared stamp: a copy materialized with an edit of its original; the original's version handed to the copy; an edit of the copy on top supersedes both (rules 3: the copy split again) |
| `gc01-checkpoint` | cut, absent versions, a late stale version giving a conservative split |
| `gc02-members-and-retire` | an unacked member blocks the cut; a retired one does not; its later edit is still delivered |
| `gc03-concurrent-checkpoints-snapshot-prune` | two concurrent checkpoints; a stale snapshot joined after them is collapsed again; held bodies pruned; a new replica served a snapshot first |
| `gc04-cut-below-a-receive-bounded-descendant` | the author's exactness check compares sets: a cut whose strict ancestors and smaller-stamp versions are equally many but different (SY22's receive bound gives a descendant a smaller stamp) is not written |

### 19.3 Property tests (3-5 replicas always)

Generator:

- **Initial**: a shared random document, or per-replica local data for join cases.
- **Operations**: random sequences of all 58 store operations plus `dismissConflict`, on random replicas. A high-conflict mode uses a small id pool and texts drawn from a few lines.
- **Clocks**: one replica +1 h, one −1 day, one jumping to +5 years and back.
- **Seal timing**: random.
- **Schedule**: at each step, deliver a random subset of a random replica's held changes to another replica, in random order (so changes wait in the buffer), with duplicates, through a randomly chosen simulated transport: relay with paging and interrupted pages; folder with segment files read in random order and partial listings; direct. Snapshot transfers are mixed in.
- **Faults**: fork injection (clone a replica's file mid-run; restore an older copy); retirement.

Properties:

- **P1 Strong convergence.** At every step, any two replicas with equal delivered sets have byte-identical canonical state and identical projections (every query's output). After `exchange_all`, all replicas are equal.
- **P2 Order independence.** For a replica's delivered set, deliver it to fresh engines in 10 random causal linearizations. Also compute it with a **batch reference** written separately: heads, graph and partition from scratch, with no incremental state. All must be equal.
- **P3 Idempotence.** Redelivering any change or snapshot changes nothing.
- **P4 Join laws.** `join(join(A,B),C) = join(A,join(B,C)) = join(B,A)…` and equals `state(S_A ∪ S_B ∪ S_C)`.
- **P5 Transport equivalence.** The same schedule over relay, folder and direct gives equal final states.
- **P6 Local round trip.** After every mutation, the view equals the state recomputed from delivered + drafts, and sealing does not change the projection.
- **P7 Invariants** after every step: the app's row invariants on the projection; BK1; no visible row with a tombstoned id; valid keys; `dseq` gap-free per chain.
- **P8 No text loss.** Every text version that was a head at some step is contained in some visible task, project or area text (original, copy, merged or divider), unless its entity was purged or a descendant supersedes it. A converted task's **title** versions are exempt: they become concurrent writes on the project's `lww` title (SY71), and the losing ones are dropped by design (§21).
- **P9 Split stability.** Copies visible at step t are visible at t+1 except for §7.15's reasons, each of which the test detects and counts. Any other reason fails. *(Since rules 4: a copy's head that a checkpoint made absent (§7.16) is followed through the cuts to the version still held that it collapsed into, and counts as covered when that version is. Coverage is computed over held versions, so an absorbed branch (case 2) whose head was collapsed looked uncovered: the sync property tests seed 77777825, where a restored device's version on a collapsed base (GC-3) merged cleanly with the branch's continuation; the never-collapsing twin also absorbs the branch there.)* *(Independent check of rules 4 and the cut fix: P8's "made absent by a checkpoint" excuse and P9's collapsed-head excuse both took a greater cut stamp for "descendant", the assumption SY22 breaks. With the count-only author restored, seeds 13000054 and 77777780 passed P8 and P9 with P11 switched off, though a head's text was gone. Both excuses now also require the cut's change to have the absent version's change strictly in its causal past; with that, the same two seeds fail P8 without P11, and 77777825 still passes.)*
- **P10 Causal LWW.** A write `w` is never beaten by any write in its causal past, such as the one whose value its author saw, whatever the stamps (skewed clocks included). `w` loses only to a write concurrent with it that has a greater stamp.
- **P11 GC safety.** With checkpoints on, projections equal those of a twin engine that never collapses, for all schedules in which every device's `hello` precedes the checkpoints. Joiner and fork schedules are still deterministic (P1) and lose no text (P8).
- **Split seals (SY81-SY88).** No property of its own: P1-P4 and P7-P11 run again on schedules whose mutations of several ops are sealed in parts under small figures, the deliveries handing the other replicas any subset of the parts in any order with their own writes in between; P6 and P1 through whole stores under small figures on both backends (the store property tests); and, as the reference a split is held to, **a store that splits shows what a store that does not split shows**: the same random mutations, clock and ids on two stores, one with small figures, after every step (editors that save on bases read before any number of seals, SY86; and, between two devices, a conflict mark dismissed before the seal, on figures that seal it in one change, a few and many). Vector: `sync/sy26`.

CI: 200 cases × 300 steps per property. A nightly job runs 10 000 cases. Failing schedules shrink to vectors in `conformance/sync/`. *(The generator is a seeded SplitMix64, not `proptest`, and failures are not shrunk automatically.)*

---

## 21. Known consequences (recorded, not questions)

- "Later version" means the later **first divergent edit** of a side (SP6). With one edit per side, that is the later edit.
- A device that has not seen a split makes non-text edits (complete, move, delete) to the original, and these also show on unwritten copies (SP27).
- §7.15: a copy can disappear when its branch becomes mergeable, or be restructured by a very stale device. Materialized copies stay, so text may exist twice. Text is never lost.
- Three or more concurrent losers with the same text become separate copies, unless they share a branch root.
- A concurrent checklist addition or tag change on a task another device converted is dropped (SY71 retargets text only).
- Project and area concurrent renames keep the later title.
- A title edit of a task made concurrently with another device converting that task into a project becomes a concurrent rename of the project (SY71), so the earlier of the two titles is dropped (P8 exempts it). Notes are retargeted and merged, not dropped.
- Reordering under a tag filter writes visible rows' keys only.
- A far-future stamp wins truly concurrent writes (§17).
- A device that joined from a stale snapshot after a checkpoint, or a forked or retired device returning, can produce conservative splits (GC-3).
- A relay compaction stores a snapshot about the size of the whole state; it pays only once the log is several times larger than that (§12.8). A device joining afterwards downloads that snapshot rather than a tail of changes.
- `deps`, `dseq` and `hlc` are visible to the relay even after E2EE (§6.1).
- Imported rows whose ids were purged get new ids (SY78).
- A seal above the body limit reaches other devices as several changes (SY81-SY88). Between two of them a peer shows part of what one mutation did (for an import: the imported rows beside the rows not yet purged), and an edit made there in that time is concurrent with the rest, so a text edit of a row the rest rewrites gives a copy. If the authoring device is lost or restored from a backup after only some parts were pushed, the other devices keep that prefix (SY41 adopts it on the restored device); the rest of the mutation is lost like any change that was never pushed.
- A change above the body limit that exists in a replica (sealed by a build before SY81; or holding an op above the op limit, from drafts of such a build or from the migration seed of a format-1 file with such a row, both of which this build still seals, SY88) is still refused by every receiver, and every later change of that device waits behind it on its peers (SY2). The device itself keeps working and its store opens again. Not solved: the fix would be to treat its body as one that was pruned, so that a snapshot carries it (§12.7).
- A row within a few hundred bytes of the op limit can still end above it without a text edit (SY88, the row); its whole-row `set` is then refused.

---

## External references

| Source | Used for |
|---|---|
| M. Kleppmann, A. R. Beresford, "A Conflict-Free Replicated JSON Datatype", IEEE TPDS 2017, arXiv:1608.03960v3, https://arxiv.org/abs/1608.03960 | MV register; `deps`; causal delivery; Lamport ids (§3.1, §5.1) |
| P. S. Almeida, A. Shoker, C. Baquero, "Delta State Replicated Data Types", arXiv:1603.01529, https://arxiv.org/abs/1603.01529 | dots, causal context and its version-vector compression, `DotFun` MV register, join (§3.4, §4.4, §5.1) |
| C. Baquero, P. S. Almeida, A. Shoker, "Pure Operation-Based Replicated Data Types", arXiv:1710.04469, https://arxiv.org/abs/1710.04469 | causal stability Def. 5.1 and the `low` oracle (§7.16, §12.8) |
| A. Bieniusa et al., "An Optimized Conflict-free Replicated Set", INRIA RR-8083, arXiv:1210.3368, https://arxiv.org/abs/1210.3368 | OR-Set (add-wins) background; this design uses grow-only and two-phase sets instead |
| N. Preguiça et al., "Dotted Version Vectors", arXiv:1011.5808, https://arxiv.org/abs/1011.5808 | version vector limits (§4.4) |
| M. Kleppmann, "Making CRDTs Byzantine Fault Tolerant", PaPoC 2022, https://martin.kleppmann.com/papers/bft-crdt-papoc22.pdf | hash-linked updates, heads; product-phase direction (§4.3, §16) |
| M. Kleppmann, A. Wiggins, P. van Hardenberg, M. McGranaghan, "Local-first software", Onward! 2019, https://www.inkandswitch.com/essay/local-first/ | the architecture's goals (§3) |
| Syncthing Block Exchange Protocol v1, https://docs.syncthing.net/specs/bep-v1.html | version vectors, index id + sequence (§4.3, §12.5) |
| M. Shapiro, N. Preguiça, C. Baquero, M. Zawirski, "A comprehensive study of Convergent and Commutative Replicated Data Types", INRIA RR-7506, 2011, https://inria.hal.science/inria-00555588 | terminology only |
| S. Kulkarni et al., HLC, https://cse.buffalo.edu/tech-reports/2014-04.pdf | HLC algorithm and bound (§4.2) |
| S. Khanna, K. Kunal, B. C. Pierce, "A Formal Investigation of Diff3", https://www.cis.upenn.edu/~bcpierce/papers/diff3-short.pdf | chunk classes, non-idempotence (§7.3) |
| rocicorp/fractional-indexing, D. Greenspan's notebook, the Figma blog | FK-1, FK-2 |
