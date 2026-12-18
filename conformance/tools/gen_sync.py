#!/usr/bin/env python3
"""Writes conformance/sync/*.json (the merge vectors).

The ops are spelled out by small helpers; every expectation is written by hand with its reasoning. `final.state` is
left out here and filled once by the Rust runner (STOW_SYNC_REGEN=1); a later run compares against it.
An existing file's `final.state` is kept when the vector is regenerated, so rerunning this script never loses it.
"""
import datetime, json, os, sys

OUT = sys.argv[1]
A, B, C = "aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb", "cccccccccccccccc"


def at(s, day=15, year=2026, minute=0):
    return f"{year}-11-{day:02}T10:{minute:02}:{s:02}.000Z"


def ms(instant):
    return int(datetime.datetime.strptime(instant, "%Y-%m-%dT%H:%M:%S.%fZ").replace(tzinfo=datetime.timezone.utc).timestamp() * 1000)


def stamp(instant, c, dev):
    return f"{ms(instant):012x}-{c:04x}-{dev}"


INBOX = {"is_inbox": True, "is_someday": False, "scheduled_at": None, "project_id": None}


def bucket(inbox=False, someday=False, date=None, project=None):
    return {"is_inbox": inbox, "is_someday": someday, "scheduled_at": date, "project_id": project}


def text(t, *base):
    return {"text": t, "base": list(base)}


def create_task(tid, title, ts, notes="", b=INBOX, **extra):
    v = {"title": text(title), "notes": text(notes), "bucket": b, "life": {"status": "open", "completed_at": None},
         "deleted_at": None, "created_at": ts, "updated_at": ts}
    v.update(extra)
    return {"op": "set", "t": "task", "id": tid, "v": v}


def setop(t, i, **v):
    return {"op": "set", "t": t, "id": i, "v": v}


def task(tid, **v):
    return setop("task", tid, **v)


def materialize(kid, original, title, title_base, notes, notes_base, ts_created, ts_updated, life=None, deleted=None, due=None, b=INBOX):
    """SP26: the whole row of a copy as its writer's view shows it."""
    return task(kid, title=text(title, *title_base), notes=text(notes, *notes_base), bucket=b, section_id=None, area_id=None, due_at=due,
                life=life or {"status": "open", "completed_at": None}, deleted_at=deleted, created_at=ts_created, updated_at=ts_updated,
                split_from=original)


def replicas(**specs):
    out = {}
    for name, (dev, clock, *ids) in specs.items():
        out[name] = {"device": dev, "clock": clock, "ids": ids[0] if ids else []}
    return out


def split_id(original, version):
    import hashlib
    b = bytearray(hashlib.sha256(f"stow/split/v1\n{original}\n{version}".encode()).digest()[:16])
    b[6] = (b[6] & 0x0F) | 0x80
    b[8] = (b[8] & 0x3F) | 0x80
    x = b.hex()
    return f"{x[0:8]}-{x[8:12]}-{x[12:16]}-{x[16:20]}-{x[20:32]}"


def strip_keys(v):
    if isinstance(v, dict):
        return {k: strip_keys(x) for k, x in v.items() if not k.startswith("_")}
    if isinstance(v, list):
        return [strip_keys(x) for x in v]
    return v


def mark(mid, with_, fields=("title",), partner="active"):
    return {"id": mid, "with_task_id": with_, "fields": list(fields), "partner_state": partner}


vectors = []


def vec(name, rules, description, reps, steps, final):
    vectors.append(strip_keys({"name": name, "rules": rules, "description": description, "replicas": reps, "steps": steps, "final": final}))


# ---------------------------------------------------------------- sy

vec("sy01-different-registers", ["SY1", "SY35", "SY47", "§7.2"],
    "Concurrent edits of different registers both survive (§7.2); updated_at is a max register.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    [
        {"on": "A", "ops": [create_task("t", "Buy milk", at(1))], "expect": {"dseq": 1, "prev": None, "deps": [], "hlc": stamp(at(1), 0, A)}},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}, "expect": {"stored": 1, "delivered": 1}},
        {"on": "A", "ops": [task("t", due_at="2026-11-20", updated_at=at(5))], "expect": {"dseq": 2, "prev": "#A.1", "deps": []}},
        {"on": "B", "ops": [task("t", area_id="ar1", updated_at=at(6))],
         "note": "B's first change: deps name A's tip, the only delivered tip (SY35)",
         "expect": {"dseq": 1, "prev": None, "deps": [[A, 1, "#A.1"]], "hlc": stamp(at(6), 0, B)}},
        {"check": "A", "projection": {"tasks": {"t": {"due_at": "2026-11-20", "area_id": None}}}},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"title": "Buy milk", "due_at": "2026-11-20", "area_id": "ar1", "updated_at": at(6),
                                                        "title_versions": ["$A.1"], "conflicts": []}}}})

vec("sy02-concurrent-same-register", ["SY20", "SY22", "§5.1"],
    "Concurrent writes of one register: the greater stamp wins; equal (l, c) is decided by the device id (bbbb > aaaa). "
    "B's clock: receiving A.1 (l = 10:00:01) with no clock read yet gives (l, 1); its local event at 10:00:05 is (10:00:05, 0), equal to A's.",
    replicas(A=(A, [at(1), at(5), at(9)]), B=(B, [at(5), at(8)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", due_at="2026-11-20")], "expect": {"hlc": stamp(at(5), 0, A)}},
        {"on": "B", "ops": [task("t", due_at="2026-11-21")], "expect": {"hlc": stamp(at(5), 0, B)}},
        {"on": "A", "ops": [task("t", life={"status": "done", "completed_at": at(9)})]},
        {"on": "B", "ops": [task("t", life={"status": "cancelled", "completed_at": at(8)})]},
        {"exchange": ["A", "B"], "via": "relay"},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"due_at": "2026-11-21", "status": "done", "completed_at": at(9)}}}})

vec("sy03-bk1-group", ["BK1", "§5.2", "§7.2"],
    "The four bucket fields are one register: the later concurrent bucket wins whole, so no merge mixes them.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(7)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", bucket=bucket(someday=True))]},
        {"on": "B", "ops": [task("t", bucket=bucket(date="2026-11-20", project="p1"))]},
        {"exchange": ["A", "B"], "via": "folder"},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"is_inbox": False, "is_someday": False, "scheduled_at": "2026-11-20", "project_id": "p1"}}}})

vec("sy04-tags-add-remove", ["SY52"],
    "Relations merge per (owner, tag): two devices attaching different tags keep both; a detach and a concurrent re-attach are decided by stamp.",
    replicas(A=(A, [at(1), at(5), at(10)]), B=(B, [at(5), at(9)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1)), setop("tag", "g1", title="one", created_at=at(1)), setop("tag", "g2", title="two", created_at=at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [{"op": "rel", "r": "task_tags", "owner": "t", "tag": "g1", "v": {"position": "a0"}}]},
        {"on": "B", "ops": [{"op": "rel", "r": "task_tags", "owner": "t", "tag": "g2", "v": {"position": "a1"}}]},
        {"exchange": ["A", "B"]},
        {"check": "B", "projection": {"task_tags": [{"task_id": "t", "tag_id": "g1", "position": "a0"}, {"task_id": "t", "tag_id": "g2", "position": "a1"}]}},
        {"on": "A", "ops": [{"op": "rel", "r": "task_tags", "owner": "t", "tag": "g2", "v": None}], "note": "detach at 10:00:10"},
        {"on": "B", "ops": [{"op": "rel", "r": "task_tags", "owner": "t", "tag": "g2", "v": {"position": "a2"}}],
         "note": "concurrent re-attach; B's clock reads 10:00:09 but its HLC is at least A's 10:00:05 from the exchange"},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"task_tags": [{"task_id": "t", "tag_id": "g1", "position": "a0"}]}})

future = "2027-11-15T10:00:00.000Z"
bound = datetime.datetime.strptime(at(1), "%Y-%m-%dT%H:%M:%S.%fZ") + datetime.timedelta(minutes=10)
bound_instant = bound.strftime("%Y-%m-%dT%H:%M:%S.000Z")
vec("sy05-causal-lww-beats-future-stamp", ["SY22", "§5.1", "§17", "P10"],
    "C's clock is a year ahead. A receives C's write with its clock at 10:00:01, so its HLC moves only to (10:10:01, 1) (SY22); "
    "A's later edit has stamp (10:10:01, 2), smaller than C's, yet replaces it because A saw it (§5.1). B's write is concurrent with both and loses to the greater stamp each time.",
    replicas(A=(A, [at(1), at(20)]), B=(B, [at(5)]), C=(C, [future])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "C", "ops": [task("t", due_at="2027-01-01")], "expect": {"hlc": stamp(future, 0, C)}},
        {"on": "B", "ops": [task("t", due_at="2026-12-24")]},
        {"exchange": ["B", "C"]},
        {"check": "B", "projection": {"tasks": {"t": {"due_at": "2027-01-01"}}}, "note": "concurrent: the far-future stamp wins (§17 layer 4)"},
        {"deliver": {"from": "C", "to": "A", "changes": ["C.1"]}},
        {"on": "A", "ops": [task("t", due_at="2026-12-31")], "expect": {"hlc": stamp(bound_instant, 2, A)}},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"due_at": "2026-12-31"}}}})

vec("sy06-trash-vs-edit", ["SY60", "§7.2"],
    "Trash is the deleted_at register: a concurrent title edit survives on the trashed task.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    [
        {"on": "A", "ops": [create_task("t", "Buy milk", at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", deleted_at=at(5))]},
        {"on": "B", "ops": [task("t", title=text("Buy oat milk", "$A.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"deleted_at": at(5), "title": "Buy oat milk", "title_versions": ["$B.1"]}}}})

vec("sy07-purge-wins", ["SY61", "SY62", "SY51"],
    "A purge wins over every op naming the id: an edit it saw (t2), a concurrent edit (t1), and a write made after seeing it (t3).",
    replicas(A=(A, [at(1), at(5), at(8)]), B=(B, [at(6), at(9)])),
    [
        {"on": "A", "ops": [create_task("t1", "one", at(1)), create_task("t2", "two", at(1)), create_task("t3", "three", at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t1", notes=text("n\n", "$A.1")), task("t2", notes=text("n\n", "$A.1"))]},
        {"on": "B", "ops": [{"op": "purge", "t": "task", "id": "t1", "successor": None}, {"op": "purge", "t": "task", "id": "t3", "successor": None}]},
        {"deliver": {"from": "B", "to": "A", "changes": ["B.1"]}},
        {"check": "A", "projection": {"tasks": {"t2": {"notes": "n\n"}}}},
        {"on": "A", "ops": [task("t3", title=text("written after the purge", "$A.1"))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "B", "ops": [{"op": "purge", "t": "task", "id": "t2", "successor": None}]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {}}})

vec("sy08-repairs-at-read-time", ["RP1", "RP2", "RP3", "RP4", "SY51"],
    "Dangling references are repaired by the projection, never written: tasks of a purged project, a purged section, a section of a purged project, "
    "relations, items and positions of purged owners or tags. A later real write shows its own values.",
    replicas(A=(A, [at(1), at(9)]), B=(B, [at(5)])),
    [
        {"on": "A", "ops": [
            setop("project", "p1", title="P1", created_at=at(1)), setop("project", "p2", title="P2", created_at=at(1)),
            setop("section", "s1", project_id="p1", title="S1", position="a0"), setop("section", "s2", project_id="p2", title="S2", position="a0"),
            create_task("ta", "in p1", at(1), b=bucket(project="p1"), section_id="s1"),
            create_task("tb", "dated in p1", at(1), b=bucket(date="2026-11-20", project="p1")),
            create_task("tc", "tagged", at(1)), create_task("td", "in s2", at(1), b=bucket(project="p2"), section_id="s2"),
            setop("tag", "g1", title="g", created_at=at(1)),
            {"op": "rel", "r": "task_tags", "owner": "ta", "tag": "g1", "v": {"position": "a0"}},
            setop("checklist_item", "i1", task_id="tc", title="step", done=False, position="a0"),
            {"op": "pos", "list": "inbox", "et": "task", "eid": "tc", "v": "a0"},
        ]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "B", "ops": [{"op": "purge", "t": "project", "id": "p1", "successor": None}, {"op": "purge", "t": "tag", "id": "g1", "successor": None},
                            {"op": "purge", "t": "task", "id": "tc", "successor": None}, {"op": "purge", "t": "section", "id": "s2", "successor": None}]},
        {"exchange": ["A", "B"]},
        {"check": "A", "projection": {
            "tasks": {"ta": {"project_id": None, "section_id": None, "is_inbox": True},
                      "tb": {"project_id": None, "section_id": None, "is_inbox": False, "scheduled_at": "2026-11-20"},
                      "td": {"project_id": "p2", "section_id": None}},
            "sections": {}, "projects": {"p2": {"title": "P2"}}, "task_tags": [], "checklist_items": {}, "positions": {}}},
        {"on": "A", "ops": [task("ta", bucket=bucket(project="p2"))], "note": "a real move writes real values"},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {"ta": {"project_id": "p2", "is_inbox": False}, "tb": {"project_id": None}, "td": {"section_id": None}}}})

vec("sy10-rollover-display", ["SY75", "RO2"],
    "Rollover is a display rule (never written): an open, active task scheduled before local_day shows local_day. Done or trashed tasks and projects do not roll.",
    replicas(A=(A, [at(1)])),
    [
        {"on": "A", "ops": [
            create_task("t1", "open", at(1), b=bucket(date="2026-11-14")),
            create_task("t2", "done", at(1), b=bucket(date="2026-11-14"), life={"status": "done", "completed_at": at(1)}),
            create_task("t3", "trashed", at(1), b=bucket(date="2026-11-14"), deleted_at=at(1)),
            create_task("t4", "future", at(1), b=bucket(date="2026-11-17")),
            setop("project", "p", title="P", schedule={"scheduled_at": "2026-11-14", "is_someday": False}),
        ]},
        {"check": "A", "local_day": "2026-11-16", "projection": {"tasks": {"t1": {"scheduled_at": "2026-11-16"}, "t2": {"scheduled_at": "2026-11-14"},
                                                                          "t3": {"scheduled_at": "2026-11-14"}, "t4": {"scheduled_at": "2026-11-17"}},
                                                                "projects": {"p": {"scheduled_at": "2026-11-14"}}}},
        {"check": "A", "local_day": "2026-11-18", "projection": {"tasks": {"t1": {"scheduled_at": "2026-11-18"}, "t2": {}, "t3": {}, "t4": {"scheduled_at": "2026-11-18"}}}},
        {"check": "A", "projection": {"tasks": {"t1": {"scheduled_at": "2026-11-14"}, "t2": {}, "t3": {}, "t4": {"scheduled_at": "2026-11-17"}}}},
    ],
    {"converged": True, "local_day": "2026-11-16", "projection": {"tasks": {"t1": {"scheduled_at": "2026-11-16"}, "t2": {}, "t3": {}, "t4": {}}}})

vec("sy13-unknown-register", ["SY48"],
    "A register this rules version does not know is kept as lww (in the row's x map) and merges like one.",
    replicas(A=(A, [at(1), at(9)]), B=(B, [at(5)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), x_future={"a": 1}), setop("project", "p", title="P", x_flag=True)]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "B", "ops": [task("t", x_future=2)]},
        {"on": "A", "ops": [task("t", x_future=3)]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"x": {"x_future": 3}}}, "projects": {"p": {"x": {"x_flag": True}}}}})

vec("sy14-rules-99-held", ["SY80", "SY2", "SY6"],
    "A change with rules 99 is held and forwarded but not delivered; a change depending on it waits; the device's own work continues.",
    replicas(A=(A, [at(5)]), B=(B, [at(1)]), C=(C, [])),
    [
        {"on": "B", "ops": [{"op": "hello"}]},
        {"deliver": {"from": "B", "to": "A", "changes": "all"}},
        {"inject": {"to": "A", "envelope": {"name": "R99", "v": 1, "device": B, "dseq": 2, "prev": "#B.1", "deps": [], "hlc": stamp(at(2), 0, B),
                                            "enc": "json-v1", "body": {"rules": 99, "ops": [{"op": "teleport"}]}}},
         "expect": {"status": "unsupported", "stored": 1}},
        {"inject": {"to": "A", "envelope": {"name": "B3", "v": 1, "device": B, "dseq": 3, "prev": "#R99", "deps": [], "hlc": stamp(at(3), 0, B),
                                            "enc": "json-v1", "body": {"rules": 1, "ops": [create_task("tb", "after the rules-99 change", at(3))]}}},
         "expect": {"status": "buffered"}},
        {"on": "A", "ops": [create_task("ta", "A keeps working", at(5))], "expect": {"status": "delivered", "deps": [[B, 1, "#B.1"]]}},
        {"exchange": ["A", "C"]},
        {"check": "C", "status": {"R99": "unsupported", "B3": "buffered", "A.1": "delivered"}, "delivered": 2},
        {"exchange_all": True},
        {"check": "B", "status": {"R99": "unsupported", "B3": "buffered"}},
    ],
    {"converged": True, "projection": {"tasks": {"ta": {}}, "members": [B]}})

vec("sy15-conversion-retarget", ["SY70", "SY71", "TX1", "§7.6"],
    "Converting t into p while B and C edit t concurrently: their notes versions join p's notes graph (TX1 resolves p's base through t); "
    "B and C both changed line 3, so p shows the winner group, the divider and the other side (§7.6). B's title write on t is a concurrent lww write on p.title and wins by stamp.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)]), C=(C, [at(7)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="a\nb\nc\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "A", "ops": [setop("project", "p", title="T", notes=text("a\nb\nc\n", "$A.1"), life={"status": "open", "completed_at": None}, created_at=at(5)),
                            {"op": "purge", "t": "task", "id": "t", "successor": {"t": "project", "id": "p"}}]},
        {"on": "B", "ops": [task("t", notes=text("a\nb\nB\n", "$A.1"), title=text("B title", "$A.1"))]},
        {"on": "C", "ops": [task("t", notes=text("a\nb\nC\n", "$A.1"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {}, "projects": {"p": {"title": "B title", "notes": "a\nb\nC\n\n\n- - -\n\na\nb\nB\n",
                                                                       "notes_versions": ["$A.2", "$B.1", "$C.1"]}}}})

vec("sy16-section-conversion", ["SY72"],
    "A concurrent rename of a section that another device converts into a project becomes a concurrent lww write on the project's title.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    [
        {"on": "A", "ops": [setop("project", "p0", title="P0"), setop("section", "s", project_id="p0", title="S", position="a0")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [setop("project", "p", title="S", created_at=at(5)), {"op": "purge", "t": "section", "id": "s", "successor": {"t": "project", "id": "p"}}]},
        {"on": "B", "ops": [setop("section", "s", title="S renamed")]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"sections": {}, "projects": {"p0": {"title": "P0"}, "p": {"title": "S renamed"}}}})

vec("sy17-two-purges-successors", ["SY63", "SY71", "TX1"],
    "Two devices convert the same task: both projects exist; the purge with the greater stamp (B's) names the effective successor, so C's concurrent notes edit goes to p2 only.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)]), C=(C, [at(7)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="a\nb\nc\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "A", "ops": [setop("project", "p1", title="T", notes=text("a\nb\nc\n", "$A.1")), {"op": "purge", "t": "task", "id": "t", "successor": {"t": "project", "id": "p1"}}]},
        {"on": "B", "ops": [setop("project", "p2", title="T", notes=text("a\nb\nc\n", "$A.1")), {"op": "purge", "t": "task", "id": "t", "successor": {"t": "project", "id": "p2"}}]},
        {"on": "C", "ops": [task("t", notes=text("a\nb\nC\n", "$A.1"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {}, "projects": {"p1": {"notes": "a\nb\nc\n", "notes_versions": ["$A.2"]},
                                                                 "p2": {"notes": "a\nb\nC\n", "notes_versions": ["$B.1", "$C.1"]}}}})

vec("sy19-fork-restore", ["SY40", "SY41", "SY42", "SY43", "SY45", "SY46", "TX1"],
    "A2 is A's file restored after A.1; it syncs before writing and adopts A.2 (no fork). A3 is another restored copy that writes first: "
    "dseq 2 again, with the very stamp of A.2 (same clock state and physical time), so every replica holds two branches of device aaaa. "
    "A3 rotates to dddd (hello, retire aaaa). The two title versions share a stamp: the greater text wins the tie (Y), X goes to a copy; "
    "the two due_at heads share a stamp: the greater canonical JSON wins.",
    replicas(A=(A, [at(1), at(5)]), B=(B, []), A2=(None, [at(30)]), A3=(None, [at(5), at(40)], ["dddddddddddddddd"])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1))]},
        {"clone": {"from": "A", "as": "A2"}},
        {"clone": {"from": "A", "as": "A3"}},
        {"on": "A", "ops": [task("t", title=text("X", "$A.1"), due_at="2026-11-20")], "expect": {"dseq": 2, "hlc": stamp(at(5), 0, A)}},
        {"exchange": ["A", "B"]},
        {"exchange": ["A2", "B"], "note": "SY41: A2 holds A.2, which extends its tip"},
        {"check": "A2", "forked": []},
        {"on": "A2", "ops": [task("t", notes=text("n\n", "$A.1"))], "expect": {"dseq": 3, "prev": "#A.2"}},
        {"on": "A3", "ops": [task("t", title=text("Y", "$A.1"), due_at="2026-11-25")], "expect": {"dseq": 2, "prev": "#A.1", "hlc": stamp(at(5), 0, A)}},
        {"exchange": ["A3", "B"]},
        {"check": "B", "forked": [A]},
        {"rotate": "A3"},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {
        "members": ["dddddddddddddddd"],
        "tasks": {"t": {"title": "Y", "due_at": "2026-11-25", "notes": "n\n", "conflicts": [mark("$A.2", "=split(t,$A.2)")]},
                  "=split(t,$A.2)": {"title": "X", "due_at": "2026-11-25", "split_from": "t", "conflicts": [mark("$A.2", "t")]}}}})

vec("sy20-dedup-and-buffer", ["SY2", "SY33", "SY37"],
    "Out-of-order and duplicated deliveries; a change waiting for its deps; envelopes refused (cid mismatch) or held as corrupt (prev or dep that does not match).",
    replicas(A=(A, []), B=(B, [at(1), at(2), at(3)]), C=(C, [at(4)])),
    [
        {"on": "B", "ops": [create_task("t", "one", at(1))]},
        {"on": "B", "ops": [task("t", title=text("two", "$B.1"))]},
        {"on": "B", "ops": [task("t", title=text("three", "$B.2"))]},
        {"deliver": {"from": "B", "to": "C", "changes": "all", "order": "reverse"}, "expect": {"stored": 3, "duplicate": 0, "delivered": 3}},
        {"deliver": {"to": "C", "changes": ["B.1", "B.2"]}, "expect": {"stored": 0, "duplicate": 2, "delivered": 0}},
        {"on": "C", "ops": [task("t", due_at="2026-11-30")], "expect": {"deps": [[B, 3, "#B.3"]]}},
        {"deliver": {"to": "A", "changes": ["C.1"]}, "expect": {"stored": 1, "delivered": 0}},
        {"check": "A", "status": {"C.1": "buffered"}, "delivered": 0},
        {"deliver": {"from": "B", "to": "A", "changes": "all"}, "expect": {"stored": 3, "delivered": 4}},
        {"inject": {"to": "A", "envelope": {"v": 1, "cid": "00000000000000000000000000000000", "device": B, "dseq": 4, "prev": "#B.3", "deps": [],
                                            "hlc": stamp(at(5), 0, B), "enc": "json-v1", "body": {"rules": 1, "ops": []}}},
         "expect": {"status": "rejected", "error": "CID_MISMATCH"}},
        {"inject": {"to": "A", "envelope": {"name": "gap", "v": 1, "device": B, "dseq": 5, "prev": "#B.1", "deps": [], "hlc": stamp(at(6), 0, B),
                                            "enc": "json-v1", "body": {"rules": 1, "ops": []}}},
         "expect": {"status": "corrupt"}},
        {"inject": {"to": "A", "envelope": {"name": "baddep", "v": 1, "device": C, "dseq": 2, "prev": "#C.1", "deps": [[B, 2, "#B.3"]],
                                            "hlc": stamp(at(7), 0, C), "enc": "json-v1", "body": {"rules": 1, "ops": []}}},
         "expect": {"status": "corrupt"}},
        {"inject": {"to": "A", "envelope": {"name": "badbody", "v": 1, "device": A, "dseq": 1, "prev": None, "deps": [], "hlc": stamp(at(8), 0, A),
                                            "enc": "json-v1", "body": {"rules": 1, "ops": [{"op": "set", "t": "task", "id": "t", "v": {"conflicts": []}}]}}},
         "expect": {"status": "corrupt", "error": "BAD_BODY"}},
        {"exchange_all": True},
        {"check": "C", "status": {"gap": "corrupt", "baddep": "corrupt", "badbody": "corrupt"}},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"title": "three", "due_at": "2026-11-30"}}}})

# ---------------------------------------------------------------- sp


def split_setup(title_edits=True):
    return [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="a\nb\nc\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
    ]


vec("sp01-title-split", ["SP1", "SP2", "SP3", "SP4", "SP5", "SP20", "SP22", "SP40", "SP44"],
    "Concurrent different titles split the task: the later first divergent edit (B's) keeps the original, A's goes to a copy whose id derives from A's version. "
    "The copy follows the original's other registers; both carry the mark.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("A's", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B's", "$A.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"title": "B's", "title_versions": ["$B.1"], "split_from": None, "conflicts": [mark("$A.2", "=split(t,$A.2)")]},
                  "=split(t,$A.2)": {"title": "A's", "title_versions": ["$A.2"], "notes": "a\nb\nc\n", "notes_versions": ["$A.1"], "split_from": "t",
                                     "created_at": at(1), "is_inbox": True, "conflicts": [mark("$A.2", "t")]}},
        "copies": [{"id": "=split(t,$A.2)", "original": "t", "root": "$A.2", "fields": ["title"], "materialized": False, "visible": True}]}})

vec("sp02-notes-clean-merge", ["TX4", "TX5", "TX7", "SP3"],
    "Concurrent notes edits two lines apart merge; the displayed versions are both heads, so the next edit supersedes both.",
    replicas(A=(A, [at(1), at(5), at(9)]), B=(B, [at(6)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", notes=text("A\nb\nc\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", notes=text("a\nb\nC\n", "$A.1"))]},
        {"exchange": ["A", "B"]},
        {"check": "A", "projection": {"tasks": {"t": {"notes": "A\nb\nC\n", "notes_versions": ["$A.2", "$B.1"], "conflicts": []}}, "copies": []}},
        {"on": "A", "ops": [task("t", notes=text("A\nb\nC\nd\n", "$A.2", "$B.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"notes": "A\nb\nC\nd\n", "notes_versions": ["$A.3"]}}, "copies": []}})

vec("sp03-false-conflict", ["SP8", "TX5"],
    "The same edit on both sides is no conflict: equal titles merge (SP8), equal notes are a false conflict in diff3.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("Same", "$A.1"), notes=text("a\nX\nc\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("Same", "$A.1"), notes=text("a\nX\nc\n", "$A.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"title": "Same", "notes": "a\nX\nc\n", "title_versions": ["$A.2", "$B.1"],
                                                        "notes_versions": ["$A.2", "$B.1"], "conflicts": []}}, "copies": []}})

vec("sp04-overlap-split", ["SP2", "SP3", "SP5", "SP21"],
    "Both changed line 2 of the notes: B's (later) stays, A's goes to a copy with the notes only; the copy's title is the original's.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", notes=text("a\nX\nc\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", notes=text("a\nY\nc\n", "$A.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"notes": "a\nY\nc\n", "conflicts": [mark("$A.2", "=split(t,$A.2)", ["notes"])]},
                  "=split(t,$A.2)": {"notes": "a\nX\nc\n", "notes_versions": ["$A.2"], "title": "T", "title_versions": ["$A.1"], "conflicts": [mark("$A.2", "t", ["notes"])]}},
        "copies": [{"id": "=split(t,$A.2)", "fields": ["notes"]}]}})

vec("sp05-title-and-notes-one-copy", ["SP20"],
    "When the same change is the losing root in title and notes, both fields go to one copy (one split).",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("TA", "$A.1"), notes=text("a\nX\nc\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("TB", "$A.1"), notes=text("a\nY\nc\n", "$A.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"title": "TB", "notes": "a\nY\nc\n", "conflicts": [mark("$A.2", "=split(t,$A.2)", ["title", "notes"])]},
                  "=split(t,$A.2)": {"title": "TA", "notes": "a\nX\nc\n", "conflicts": [mark("$A.2", "t", ["title", "notes"])]}},
        "copies": [{"id": "=split(t,$A.2)", "fields": ["title", "notes"]}]}})

vec("sp06-three-heads-fold", ["SP2", "SP3", "TX5"],
    "Three concurrent notes heads. Rank by side root: C, B, A. G = {C}; B merges cleanly with C (line 3 vs line 1), so G = {B, C}; A conflicts with B (both line 3) and goes to a copy.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)]), C=(C, [at(7)])),
    split_setup() + [
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "A", "ops": [task("t", notes=text("a\nb\nX\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", notes=text("a\nb\nY\n", "$A.1"))]},
        {"on": "C", "ops": [task("t", notes=text("A\nb\nc\n", "$A.1"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"notes": "A\nb\nY\n", "notes_versions": ["$B.1", "$C.1"], "conflicts": [mark("$A.2", "=split(t,$A.2)", ["notes"])]},
                  "=split(t,$A.2)": {"notes": "a\nb\nX\n", "notes_versions": ["$A.2"]}}}})

vec("sp07-winner-by-side-root", ["SP2", "SP6", "SP29"],
    "A edits twice (10:00:05, 10:00:07), B once in between (10:00:06). The winner is the side whose first divergent edit is later (B), although A typed last. "
    "A keeps typing without seeing B: the copy keeps its id and shows A's latest text.",
    replicas(A=(A, [at(1), at(5), at(7), at(9)]), B=(B, [at(6)]), C=(C, [])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("A1", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1"))]},
        {"on": "A", "ops": [task("t", title=text("A2", "$A.2"))]},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"deliver": {"from": "B", "to": "C", "changes": ["B.1"]}},
        {"check": "C", "projection": {"tasks": {"t": {"title": "B"}, "=split(t,$A.2)": {"title": "A2", "title_versions": ["$A.3"]}}}},
        {"on": "A", "ops": [task("t", title=text("A3", "$A.3"))]},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.4"]}},
        {"check": "C", "projection": {"tasks": {"t": {"title": "B"}, "=split(t,$A.2)": {"title": "A3", "title_versions": ["$A.4"]}}}},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"title": "B"}, "=split(t,$A.2)": {"title": "A3"}}}})

vec("sp08-split-vs-delete-unaware", ["SP22", "SP26", "SP27", "Q4"],
    "A device that never saw the split completes the task: the unwritten copy follows (Q4). C, which shows the split, then writes the copy (materializes it). "
    "A then trashes the original: the materialized copy no longer follows.",
    replicas(A=(A, [at(1), at(5), at(7), at(9)]), B=(B, [at(6)]), C=(C, [at(8)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("A", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1"))]},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"deliver": {"from": "B", "to": "C", "changes": ["B.1"]}},
        {"on": "A", "ops": [task("t", life={"status": "done", "completed_at": at(7)})]},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.3"]}},
        {"check": "C", "projection": {"tasks": {"t": {"status": "done"}, "=split(t,$A.2)": {"status": "done", "title": "A"}}}},
        {"on": "C", "ops": [materialize("=split(t,$A.2)", "t", "A", ["$A.2"], "a\nb\nc\n", ["$A.1"], at(1), at(1), life={"status": "done", "completed_at": at(7)})]},
        {"on": "A", "ops": [task("t", deleted_at=at(9))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"deleted_at": at(9), "status": "done", "conflicts": [mark("$A.2", "=split(t,$A.2)")]},
                                                 "=split(t,$A.2)": {"deleted_at": None, "status": "done", "title": "A", "conflicts": [mark("$A.2", "t", partner="trashed")]}},
                                       "copies": [{"id": "=split(t,$A.2)", "materialized": True, "visible": True}]}})

vec("sp09-split-vs-purge", ["SP28", "SY62", "SP40"],
    "Purging an original: its unwritten copy vanishes with it; a materialized copy survives, and its mark says the other task was permanently deleted.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6), at(9)]), C=(C, [at(8)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1)), create_task("u", "U", at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", title=text("A", "$A.1")), task("u", title=text("A", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1")), task("u", title=text("B", "$A.1"))]},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"deliver": {"from": "B", "to": "C", "changes": "all"}},
        {"on": "C", "ops": [materialize("=split(u,$A.2)", "u", "A", ["$A.2"], "", ["$A.1"], at(1), at(1))]},
        {"on": "B", "ops": [{"op": "purge", "t": "task", "id": "t", "successor": None}, {"op": "purge", "t": "task", "id": "u", "successor": None}]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"=split(u,$A.2)": {"title": "A", "split_from": "u", "conflicts": [mark("$A.2", "u", partner="purged")]}}}})

vec("sp10-redirect-unaware-device-continues", ["SP21", "SP6", "SP29"],
    "A keeps saving on the losing side without ever seeing B: each of its versions extends the branch, so it shows in the same copy (the redirect), never in the original.",
    replicas(A=(A, [at(1), at(5), at(7), at(9)]), B=(B, [at(6)]), C=(C, [])),
    split_setup() + [
        {"on": "A", "ops": [task("t", notes=text("a\nX\nc\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", notes=text("a\nY\nc\n", "$A.1"))]},
        {"deliver": {"from": "B", "to": "C", "changes": "all"}},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.2"]}},
        {"check": "C", "projection": {"tasks": {"t": {"notes": "a\nY\nc\n"}, "=split(t,$A.2)": {"notes": "a\nX\nc\n"}}}},
        {"on": "A", "ops": [task("t", notes=text("a\nX\nc\nd\n", "$A.2"))]},
        {"on": "A", "ops": [task("t", notes=text("a\nX2\nc\nd\n", "$A.3"))]},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.3"]}},
        {"check": "C", "projection": {"tasks": {"t": {"notes": "a\nY\nc\n"}, "=split(t,$A.2)": {"notes": "a\nX\nc\nd\n", "notes_versions": ["$A.3"]}}}},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.4"]}},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"notes": "a\nY\nc\n", "notes_versions": ["$B.1"]},
                                                 "=split(t,$A.2)": {"notes": "a\nX2\nc\nd\n", "notes_versions": ["$A.4"]}}}})

vec("sp11-nested-splits", ["SP21", "SP26"],
    "A conflict inside a copy splits the copy again; the nested copy's id derives from the copy's id (SP21, v1 SP29).",
    replicas(A=(A, [at(1), at(5), at(9)]), B=(B, [at(6), at(10)]), C=(C, [at(8)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("A's", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B's", "$A.1"))]},
        {"exchange_all": True},
        {"on": "C", "ops": [materialize("=split(t,$A.2)", "t", "A's", ["$A.2"], "a\nb\nc\n", ["$A.1"], at(1), at(1))]},
        {"exchange_all": True},
        {"on": "A", "ops": [task("=split(t,$A.2)", title=text("K-A", "$C.1"))]},
        {"on": "B", "ops": [task("=split(t,$A.2)", title=text("K-B", "$C.1"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {
        "t": {"title": "B's", "conflicts": [mark("$A.2", "=split(t,$A.2)")]},
        "=split(t,$A.2)": {"title": "K-B", "split_from": "t", "conflicts": [mark("$A.2", "t"), mark("$A.3", "=split(=split(t,$A.2),$A.3)")]},
        "=split(=split(t,$A.2),$A.3)": {"title": "K-A", "split_from": "=split(t,$A.2)", "conflicts": [mark("$A.3", "=split(t,$A.2)")]}}}})

vec("sp12-copy-overlay-and-materialize", ["SP22", "SP26", "SP27"],
    "An unwritten copy follows the original's due date; B and C materialize it concurrently and converge; afterwards the copy keeps its own due date.",
    replicas(A=(A, [at(1), at(5), at(7), at(20)]), B=(B, [at(6), at(9)]), C=(C, [at(10)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("A", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1"))]},
        {"on": "A", "ops": [task("t", due_at="2026-11-20")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"deliver": {"from": "B", "to": "C", "changes": "all"}},
        {"check": "C", "projection": {"tasks": {"t": {"due_at": "2026-11-20"}, "=split(t,$A.2)": {"due_at": "2026-11-20"}}}},
        {"on": "B", "ops": [materialize("=split(t,$A.2)", "t", "A", ["$A.2"], "a\nb\nc\n", ["$A.1"], at(1), at(1), due="2026-11-20")]},
        {"on": "C", "ops": [materialize("=split(t,$A.2)", "t", "A", ["$A.2"], "a\nb\nc\n", ["$A.1"], at(1), at(1), due="2026-11-20")]},
        {"exchange_all": True},
        {"on": "A", "ops": [task("t", due_at="2026-11-30")]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"due_at": "2026-11-30", "title": "B"},
                                                 "=split(t,$A.2)": {"due_at": "2026-11-20", "title": "A", "title_versions": ["$B.2", "$C.1"]}},
                                       "copies": [{"id": "=split(t,$A.2)", "materialized": True}]}})

vec("sp13-copy-order-in-lists", ["SP25"],
    "A copy with no position of its own in a list takes its original's key, and the split path puts it right after the original.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1)), create_task("u", "U", at(1)),
                            {"op": "pos", "list": "inbox", "et": "task", "eid": "t", "v": "a0"}, {"op": "pos", "list": "inbox", "et": "task", "eid": "u", "v": "a1"}]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", title=text("A", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"positions": {"inbox": [["task", "t", "a0", False], ["task", "=split(t,$A.2)", "a0", True], ["task", "u", "a1", False]]}}})

vec("sp14-copy-checklist-tags", ["SP23", "SP24"],
    "An unwritten copy has the original's checklist items under derived ids, and the original's tags; both follow the original.",
    replicas(A=(A, [at(1), at(5), at(7)]), B=(B, [at(6)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1)), setop("tag", "g1", title="g"), {"op": "rel", "r": "task_tags", "owner": "t", "tag": "g1", "v": {"position": "a0"}},
                            setop("checklist_item", "i1", task_id="t", title="step", done=False, position="a0", created_at=at(1))]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", title=text("A", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1"))]},
        {"on": "A", "ops": [setop("checklist_item", "i1", done=True)]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {
        "checklist_items": {"i1": {"task_id": "t", "done": True}, "=item(t,$A.2,i1)": {"task_id": "=split(t,$A.2)", "title": "step", "done": True}},
        "task_tags": [{"task_id": "=split(t,$A.2)", "tag_id": "g1", "position": "a0"}, {"task_id": "t", "tag_id": "g1", "position": "a0"}]}})

vec("sp15-marks", ["SP40", "SP41", "SP43"],
    "Clearing a mark on both tasks removes it for good; a new conflict on the same task has a new branch root, so its mark shows. The old copy keeps its id (its branch still loses) without a mark.",
    replicas(A=(A, [at(1), at(5), at(11)]), B=(B, [at(6), at(8), at(12)])),
    split_setup() + [
        {"on": "A", "ops": [task("t", title=text("A", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1"))]},
        {"exchange": ["A", "B"]},
        {"on": "B", "ops": [{"op": "clear", "task": "t", "mark": "$A.2"}, {"op": "clear", "task": "=split(t,$A.2)", "mark": "$A.2"}]},
        {"exchange": ["A", "B"]},
        {"check": "A", "projection": {"tasks": {"t": {"conflicts": []}, "=split(t,$A.2)": {"conflicts": []}}}},
        {"on": "A", "ops": [task("t", title=text("A2", "$B.1"))]},
        {"on": "B", "ops": [task("t", title=text("B2", "$B.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {
        "t": {"title": "B2", "conflicts": [mark("$A.3", "=split(t,$A.3)")]},
        "=split(t,$A.2)": {"title": "A", "conflicts": []},
        "=split(t,$A.3)": {"title": "A2", "conflicts": [mark("$A.3", "t")]}}}})

vec("sp16-absorb", ["§7.15", "SP3", "SP40"],
    "A keeps typing on the losing side without seeing B and makes its branch mergeable (it reverts line 2 and appends a line): the branch joins the winner group (§7.15 case 2). "
    "t's unwritten copy goes away; u's copy was materialized by C first, so it stays with its own text (duplication, no loss) and without a mark.",
    replicas(A=(A, [at(1), at(5), at(9)]), B=(B, [at(6)]), C=(C, [at(8)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="a\nb\nc\n"), create_task("u", "U", at(1), notes="a\nb\nc\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", notes=text("a\nX\nc\n", "$A.1")), task("u", notes=text("a\nX\nc\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", notes=text("a\nY\nc\n", "$A.1")), task("u", notes=text("a\nY\nc\n", "$A.1"))]},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"deliver": {"from": "B", "to": "C", "changes": "all"}},
        {"check": "C", "projection": {"copies": sorted([{"id": "=split(t,$A.2)", "visible": True, "_k": split_id("t", stamp(at(5), 0, A))},
                                                        {"id": "=split(u,$A.2)", "visible": True, "_k": split_id("u", stamp(at(5), 0, A))}], key=lambda c: c.pop("_k") if False else c["_k"])}},
        {"on": "C", "ops": [materialize("=split(u,$A.2)", "u", "U", ["$A.1"], "a\nX\nc\n", ["$A.2"], at(1), at(1))]},
        {"on": "A", "ops": [task("t", notes=text("a\nb\nc\nz\n", "$A.2")), task("u", notes=text("a\nb\nc\nz\n", "$A.2"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"notes": "a\nY\nc\nz\n", "notes_versions": ["$B.1", "$A.3"], "conflicts": []},
                  "u": {"notes": "a\nY\nc\nz\n", "conflicts": []},
                  "=split(u,$A.2)": {"notes": "a\nX\nc\n", "split_from": "u", "conflicts": []}},
        "copies": []}})

vec("sp17-converted-copy-redirect", ["SY70", "SY71", "SP21", "SP26", "TX1"],
    "C converts the copy K (materializing it first, SP26). A, which never saw the split, keeps editing its side: the version is stored on t and handed to K's branch (SP21), "
    "and K's purge is concurrent with it, so it is retargeted to K's successor p (SY71 over assigned(K)) and merges with p's notes. "
    "p's own first version is based on K's displayed version, which TX1 finds through K's written split_from.",
    replicas(A=(A, [at(1), at(5), at(9)]), B=(B, [at(6)]), C=(C, [at(8)])),
    split_setup() + [
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "A", "ops": [task("t", notes=text("a\nX\nc\n", "$A.1"))]},
        {"on": "B", "ops": [task("t", notes=text("a\nY\nc\n", "$A.1"))]},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.2"]}},
        {"deliver": {"from": "B", "to": "C", "changes": ["B.1"]}},
        {"on": "C", "ops": [materialize("=split(t,$A.2)", "t", "T", ["$A.1"], "a\nX\nc\n", ["$A.2"], at(1), at(1)),
                            setop("project", "p", title="T", notes=text("a\nX\nc\n", "$A.2"), life={"status": "open", "completed_at": None}, created_at=at(8)),
                            {"op": "purge", "t": "task", "id": "=split(t,$A.2)", "successor": {"t": "project", "id": "p"}}]},
        {"on": "A", "ops": [task("t", notes=text("a\nX\nc\nd\n", "$A.2"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"notes": "a\nY\nc\n", "conflicts": [mark("$A.2", "=split(t,$A.2)", ["notes"], "purged")]}},
        "projects": {"p": {"title": "T", "notes": "a\nX\nc\nd\n", "notes_versions": ["$C.1", "$A.3"]}}}})

# ---------------------------------------------------------------- added by an independent check of the engine

D = "dddddddddddddddd"
K1 = "=split(t,$A.2)"
K2 = "=split(=split(t,$A.2),$A.3)"

vec("sp18-nested-copy-materialized-alone", ["SP21", "SP26", "TX1", "SP25"],
    "A copy of a copy (K2) is materialized while its parent copy K1 was never written, so K2's written split_from names a task with no row. "
    "K2 must still take its branch from K1 (an unaware device's edit lands in it, SP21) and its materialized versions must resolve their "
    "parents through K1 to t (TX1), so the edit merges cleanly instead of being lost or splitting again. "
    "Sides: B's Y (root B.1 at 10:00:06) beats A's side (root A.2 at :05) on t; inside K1, D's X2 (root D.1 at :10) beats A's X1 (root A.3 at :09).",
    replicas(A=(A, [at(1), at(5), at(9), at(20)]), B=(B, [at(6)]), C=(C, [at(12)]), D=(D, [at(10)])),
    split_setup() + [
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "A", "ops": [task("t", notes=text("a\nX\nc\n", "$A.1"))]},
        {"deliver": {"from": "A", "to": "D", "changes": "all"}},
        {"on": "B", "ops": [task("t", notes=text("a\nY\nc\n", "$A.1"))]},
        {"on": "A", "ops": [task("t", notes=text("a\nX1\nc\n", "$A.2"))]},
        {"on": "D", "ops": [task("t", notes=text("a\nX2\nc\n", "$A.2"))]},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"deliver": {"from": "B", "to": "C", "changes": "all"}},
        {"deliver": {"from": "D", "to": "C", "changes": "all"}},
        {"check": "C", "projection": {"tasks": {
            "t": {"notes": "a\nY\nc\n"}, K1: {"notes": "a\nX2\nc\n", "split_from": "t"}, K2: {"notes": "a\nX1\nc\n", "split_from": K1}}}},
        {"on": "C", "ops": [materialize(K2, K1, "T", ["$A.1"], "a\nX1\nc\n", ["$A.3"], at(1), at(1), due="2026-11-20")]},
        {"on": "A", "ops": [task("t", notes=text("a\nX1\nc\nd\n", "$A.3"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"notes": "a\nY\nc\n", "conflicts": [mark("$A.2", K1, ["notes"])]},
                  K1: {"notes": "a\nX2\nc\n", "notes_versions": ["$D.1"], "split_from": "t", "due_at": None,
                       "conflicts": [mark("$A.2", "t", ["notes"]), mark("$A.3", K2, ["notes"])]},
                  K2: {"title": "T", "notes": "a\nX1\nc\nd\n", "notes_versions": ["$C.1", "$A.4"], "split_from": K1, "due_at": "2026-11-20",
                       "conflicts": [mark("$A.3", K1, ["notes"])]}}}})

vec("sp19-copy-taken-out-of-a-list", ["SP25", "SP26"],
    "A copy inherits its original's position only in lists where it has no position register of its own (SP25). B materializes the copy and moves it "
    "from the Inbox to Today: its null Inbox position keeps it out of the Inbox although the original is still there.",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6), at(8)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1)), create_task("u", "U", at(1)),
                            {"op": "pos", "list": "inbox", "et": "task", "eid": "t", "v": "a0"}, {"op": "pos", "list": "inbox", "et": "task", "eid": "u", "v": "a1"}]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [task("t", title=text("A", "$A.1"))]},
        {"on": "B", "ops": [task("t", title=text("B", "$A.1"))]},
        {"exchange": ["A", "B"]},
        {"check": "B", "projection": {"positions": {"inbox": [["task", "t", "a0", False], ["task", K1, "a0", True], ["task", "u", "a1", False]]}}},
        {"on": "B", "ops": [materialize(K1, "t", "A", ["$A.2"], "", ["$A.1"], at(1), at(1), b=bucket(date="2026-11-16")),
                            {"op": "pos", "list": "inbox", "et": "task", "eid": K1, "v": None},
                            {"op": "pos", "list": "today", "et": "task", "eid": K1, "v": "a0"}]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"title": "B", "is_inbox": True}, "u": {}, K1: {"title": "A", "is_inbox": False, "scheduled_at": "2026-11-16"}},
        "positions": {"inbox": [["task", "t", "a0", False], ["task", "u", "a1", False]], "today": [["task", K1, "a0", False]]}}})

vec("sy21-summary-stops-at-a-gap", ["§12.4", "SY2"],
    "C holds A.2 without A.1 (buffered). Its summary must not advertise A.2: B computes the prev-closure of a tip with its own headers, so an "
    "advertised A.2 would make B believe C has A.1 and send nothing, and with A gone C would wait forever (§12.4).",
    replicas(A=(A, [at(1), at(2)]), B=(B, []), C=(C, [])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1))]},
        {"on": "A", "ops": [task("t", due_at="2026-11-20")]},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.2"]}, "expect": {"stored": 1, "duplicate": 0, "delivered": 0}},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}, "expect": {"stored": 2, "delivered": 2}},
        {"check": "C", "status": {"A.2": "buffered"}, "delivered": 0},
        {"exchange": ["B", "C"]},
        {"check": "C", "status": {"A.1": "delivered", "A.2": "delivered"}, "delivered": 2},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"due_at": "2026-11-20"}}}})

vec("sy22-later-plain-purge-beats-a-conversion", ["SY63", "SY71", "SY62", "TX1"],
    "A converts t into p while B, concurrently and later by stamp, purges t with no successor. The effective purge (SY63) is B's, so C's concurrent "
    "notes edit of t is not retargeted to p (retargeting goes to the effective successor only) and is gone with the purge (Q1). p keeps the notes "
    "the conversion wrote, whose base still resolves through t (TX1 links every successor a purge named).",
    replicas(A=(A, [at(1), at(5)]), B=(B, [at(6)]), C=(C, [at(7)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="a\nb\nc\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "A", "ops": [setop("project", "p", title="T", notes=text("a\nb\nc\n", "$A.1"), life={"status": "open", "completed_at": None}, created_at=at(5)),
                            {"op": "purge", "t": "task", "id": "t", "successor": {"t": "project", "id": "p"}}]},
        {"on": "B", "ops": [{"op": "purge", "t": "task", "id": "t", "successor": None}]},
        {"on": "C", "ops": [task("t", notes=text("a\nb\nc\nd\n", "$A.1"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {}, "projects": {"p": {"title": "T", "notes": "a\nb\nc\n", "notes_versions": ["$A.2"]}}}})

DIV = "\n\n- - -\n\n"

vec("sy23-project-notes-divider-nested", ["§7.6", "SP2", "SP3", "SP5", "TX7", "Q2"],
    "Three sides on a project's notes: C's Z (root C.1 at :07) wins; A's side (root A.2 at :05) has two heads, A.3 and D.1, that also conflict with each "
    "other, so the branch is laid out recursively (D.1's later root first). The displayed versions are all heads, so B's edit on top of the divider "
    "text supersedes all three (Q2).",
    replicas(A=(A, [at(1), at(5), at(9)]), B=(B, [at(20)]), C=(C, [at(7)]), D=(D, [at(10)])),
    [
        {"on": "A", "ops": [setop("project", "p", title="P", notes=text("a\nb\nc\n"), life={"status": "open", "completed_at": None}, created_at=at(1))]},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "A", "ops": [setop("project", "p", notes=text("a\nX\nc\n", "$A.1"))]},
        {"deliver": {"from": "A", "to": "D", "changes": "all"}},
        {"on": "C", "ops": [setop("project", "p", notes=text("a\nZ\nc\n", "$A.1"))]},
        {"on": "A", "ops": [setop("project", "p", notes=text("a\nX1\nc\n", "$A.2"))]},
        {"on": "D", "ops": [setop("project", "p", notes=text("a\nX2\nc\n", "$A.2"))]},
        {"exchange_all": True},
        {"check": "B", "projection": {"projects": {"p": {"notes": "a\nZ\nc\n" + DIV + "a\nX2\nc\n" + DIV + "a\nX1\nc\n",
                                                        "notes_versions": ["$C.1", "$A.3", "$D.1"]}}, "tasks": {}, "copies": []}},
        {"on": "B", "ops": [setop("project", "p", notes=text("a\nZ\nc\nX1 and X2\n", "$C.1", "$A.3", "$D.1"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"projects": {"p": {"notes": "a\nZ\nc\nX1 and X2\n", "notes_versions": ["$B.1"]}}}})

vec("sy24-retargeted-title-vs-a-later-rename", ["SY71", "Q2", "§5.1"],
    "A converts t into p and then renames p (causally after the purge). B never saw the conversion and retitles t: the write is concurrent with both, "
    "so it competes with the rename as a concurrent lww write on p.title, and its greater stamp wins.",
    replicas(A=(A, [at(1), at(5), at(7)]), B=(B, [at(9)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="a\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"on": "A", "ops": [setop("project", "p", title="T", notes=text("a\n", "$A.1"), life={"status": "open", "completed_at": None}, created_at=at(5)),
                            {"op": "purge", "t": "task", "id": "t", "successor": {"t": "project", "id": "p"}}]},
        {"on": "A", "ops": [setop("project", "p", title="P2")]},
        {"check": "A", "projection": {"projects": {"p": {"title": "P2"}}, "tasks": {}}},
        {"on": "B", "ops": [task("t", title=text("B title", "$A.1"))]},
        {"exchange": ["A", "B"]},
    ],
    {"converged": True, "projection": {"tasks": {}, "projects": {"p": {"title": "B title", "notes": "a\n"}}}})

vec("sy25-snapshot-releases-the-buffer", ["§12.7", "SY2", "§3.4"],
    "B holds A.3 waiting for A.1 and A.2. Joining C's snapshot (which covers A.1 and A.2 but carries no bodies) makes them delivered, so A.3 is "
    "delivered right away; B can then forward A.1 and A.2 only as a snapshot.",
    replicas(A=(A, [at(1), at(2), at(3)]), B=(B, []), C=(C, [])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1))]},
        {"on": "A", "ops": [task("t", due_at="2026-11-20")]},
        {"on": "A", "ops": [task("t", area_id="ar1")]},
        {"deliver": {"from": "A", "to": "B", "changes": ["A.3"]}, "expect": {"stored": 1, "delivered": 0}},
        {"deliver": {"from": "A", "to": "C", "changes": ["A.1", "A.2"]}, "expect": {"stored": 2, "delivered": 2}},
        {"snapshot": {"from": "C", "to": "B"}},
        {"check": "B", "status": {"A.3": "delivered"}, "delivered": 3, "projection": {"tasks": {"t": {"due_at": "2026-11-20", "area_id": "ar1"}}}},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"due_at": "2026-11-20", "area_id": "ar1"}}}})

# ---------------------------------------------------------------- rules 2

KP = "=split(t,$B.1)"

vec("sp20-purged-copy-stays-gone", ["SP30", "Q1", "SY62", "SY80", "SP21"],
    "§7.15 case 6 (found by a property test, seed 130067353458): the original says delta, its copy (B's earlier edit) eps, their "
    "ancestor beta/gamma. A purges the copy (rules 2). A then types the ancestor's text into the original: under rules 1 the purged branch, "
    "still a head stored on t, merged cleanly with it and the original showed eps. SP30: the branch the copy held in the purge's past is "
    "superseded, so the original shows what was typed. C, which never saw the split or the purge, keeps typing on the eps side; its version only "
    "continues the purged branch, so it stays gone too. No copy and no mark remain.",
    replicas(A=(A, [at(1), at(6), at(8), at(9)]), B=(B, [at(5)]), C=(C, [at(7)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="beta\ngamma\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "B", "ops": [task("t", notes=text("eps\n", "$A.1"))]},
        {"on": "A", "ops": [task("t", notes=text("delta\n", "$A.1"))]},
        {"deliver": {"from": "B", "to": "C", "changes": ["B.1"]}},
        {"exchange": ["A", "B"]},
        {"check": "A", "projection": {"tasks": {"t": {"notes": "delta\n", "notes_versions": ["$A.2"], "conflicts": [mark("$B.1", KP, ["notes"])]},
                                                KP: {"notes": "eps\n", "notes_versions": ["$B.1"], "conflicts": [mark("$B.1", "t", ["notes"])]}},
                                      "copies": [{"id": KP, "original": "t", "root": "$B.1", "fields": ["notes"], "materialized": False, "visible": True}]}},
        {"on": "A", "rules": 2, "ops": [{"op": "purge", "t": "task", "id": KP, "successor": None}],
         "note": "emptying the Trash after the copy was trashed; the copy was never written, so only the purge is needed"},
        {"check": "A", "projection": {"tasks": {"t": {"notes": "delta\n", "notes_versions": ["$A.2"], "conflicts": []}}, "copies": []}},
        {"on": "A", "rules": 2, "ops": [task("t", notes=text("beta\ngamma\n", "$A.2"))]},
        {"check": "A", "projection": {"tasks": {"t": {"notes": "beta\ngamma\n", "notes_versions": ["$A.4"], "conflicts": []}}, "copies": []}},
        {"on": "C", "rules": 2, "ops": [task("t", notes=text("eps\nmore\n", "$B.1"))]},
        {"check": "C", "projection": {"tasks": {"t": {"notes": "eps\nmore\n", "notes_versions": ["$C.1"]}}}},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"notes": "beta\ngamma\n", "notes_versions": ["$A.4"], "conflicts": []}}, "copies": []}})

# ---------------------------------------------------------------- rules 4: a shared stamp names what the copy showed

K21 = "=split(t,$B.1)"

vec("sp21-shared-stamp-handed-branch", ["TX1", "SP21", "SP26", "SY25"],
    "Found by a property test (P8, seed 1000079). B's change B.1 is the root of the losing title side, and it also wrote t's notes (same text). C, which "
    "shows the title split, edits t's notes: SP26 materializes the copy in the same change, so C.2 writes the copy's notes (x, as the copy "
    "showed them) and t's notes (q), one stamp on two entities of one lineage. A's concurrent z then outranks the B.1 side of t's notes, so "
    "t's C.2 goes to the copy as its handed branch (SP21): the copy shows its own C.2 and t's C.2 merged (q), under the one stamp C.2. "
    "B edits the copy on top of that. Under rules 3, TX1 resolved B.2's parent C.2 to the copy's own version only: t's C.2 stayed a head "
    "of the copy, conflicted with B.2 (both replace x) and split the copy again, showing q again. Rules 4: the stamp also names the "
    "versions with it that the copy displayed (its assigned set), so B.2 supersedes both. In the seed the edit on top was a conversion of "
    "the copy: the project showed the text, but the original's version was outside the project's history, so P8 counted it lost.",
    replicas(A=(A, [at(1), at(8)]), B=(B, [at(5), at(9)]), C=(C, [at(6), at(7)])),
    [
        {"on": "A", "ops": [create_task("t", "T", at(1), notes="x\n")]},
        {"deliver": {"from": "A", "to": "B", "changes": "all"}},
        {"deliver": {"from": "A", "to": "C", "changes": "all"}},
        {"on": "B", "ops": [task("t", title=text("TB", "$A.1"), notes=text("x\n", "$A.1"))]},
        {"on": "C", "ops": [task("t", title=text("TC", "$A.1"))]},
        {"deliver": {"from": "B", "to": "C", "changes": "all"}},
        {"check": "C", "projection": {"tasks": {"t": {"title": "TC", "notes": "x\n", "notes_versions": ["$B.1"]},
                                                K21: {"title": "TB", "notes": "x\n", "notes_versions": ["$B.1"]}},
                                      "copies": [{"id": K21, "original": "t", "root": "$B.1", "fields": ["title"], "materialized": False, "visible": True}]}},
        {"on": "C", "ops": [materialize(K21, "t", "TB", ["$B.1"], "x\n", ["$B.1"], at(1), at(1)), task("t", notes=text("q\n", "$B.1"))],
         "note": "SP26: the copy's row as C shows it, and the edit of t, in one change"},
        {"on": "A", "ops": [task("t", notes=text("z\n", "$A.1"))], "note": "A.2 (10:00:08) is later than B.1 (10:00:05): its side wins t's notes"},
        {"exchange_all": True},
        {"check": "B", "projection": {"tasks": {"t": {"title": "TC", "notes": "z\n", "notes_versions": ["$A.2"]},
                                                K21: {"title": "TB", "notes": "q\n", "notes_versions": ["$C.2"]}},
                                      "copies": [{"id": K21, "original": "t", "root": "$B.1", "fields": ["title", "notes"], "materialized": True, "visible": True}]}},
        {"on": "B", "rules": 4, "ops": [task(K21, notes=text("q\nmore\n", "$C.2"))], "note": "C.2 names the copy's own version and t's, both displayed"},
        {"check": "B", "projection": {"tasks": {"t": {"notes": "z\n"}, K21: {"notes": "q\nmore\n", "notes_versions": ["$B.2"]}}}},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"title": "TC", "notes": "z\n", "notes_versions": ["$A.2"], "conflicts": [mark("$B.1", K21, ["title", "notes"])]},
                  K21: {"title": "TB", "notes": "q\nmore\n", "notes_versions": ["$B.2"], "conflicts": [mark("$B.1", "t", ["title", "notes"])]}},
        "copies": [{"id": K21, "original": "t", "root": "$B.1", "fields": ["title", "notes"], "materialized": True, "visible": True}]}})

# ---------------------------------------------------------------- rules 3: checkpoints

D, E = "dddddddddddddddd", "eeeeeeeeeeeeeeee"
HELLO = {"op": "hello"}
N0, N1, N2 = "a\nb\nc\nd\ne\n", "A\nb\nc\nd\ne\n", "A\nB\nc\nd\ne\n"
NC = "a\nb\nc\nd\nE\n"
KG = "=split(t,$A.4)"

vec("gc01-checkpoint", ["GC-1", "GC-2", "GC-3", "§12.8", "SY45"],
    "A and B are members (hello). A writes three versions of t's notes. A checkpoint needs them stable: B must have written a change "
    "whose past holds them, so before B's ack A finds no cut. After the ack, the cut is A.4 and A.2, A.3 become absent on every replica "
    "that delivers the checkpoint. C is not a member: it joined from A's snapshot taken right after A.2 and edits line 5 on top of A.2. "
    "With A.2 absent, C.1 is a root (GC-3): base \"\" against A.4, a conflict, so a split (C.1, written later, wins; A.4's text goes to "
    "the copy). A replica that never collapsed would have merged both edits cleanly against A.2 (a\u2192A, b\u2192B, e\u2192E): the "
    "conservative split is the cost GC-3 accepts, and no text is lost.",
    replicas(A=(A, [at(1), at(3), at(5), at(6), at(10)]), B=(B, [at(2), at(8)]), C=(C, [at(20)])),
    [
        {"on": "A", "ops": [HELLO]},
        {"on": "B", "ops": [HELLO]},
        {"exchange": ["A", "B"]},
        {"on": "A", "ops": [create_task("t", "T", at(3), notes=N0)]},
        {"snapshot": {"from": "A", "to": "C"}},
        {"on": "A", "ops": [task("t", notes=text(N1, "$A.2"))]},
        {"on": "A", "ops": [task("t", notes=text(N2, "$A.3"))]},
        {"checkpoint": "A", "expect": {"cuts": [], "absent": 0}, "note": "B's only change (its hello) holds none of A.2-A.4"},
        {"exchange": ["A", "B"]},
        {"checkpoint": "A", "expect": {"cuts": [], "absent": 0}, "note": "B has them now, but stability needs a change of B that shows it"},
        {"ack": "B", "expect": True, "note": "B wrote nothing since it received A's changes with ops"},
        {"exchange": ["A", "B"]},
        {"checkpoint": "A", "expect": {"cuts": [["task", "t", "notes", "$A.4"]], "absent": 2},
         "note": "the title has one version (nothing to cut); A.4 is the latest stable version and every version is its ancestor or itself"},
        {"check": "A", "versions": {"task:t:notes": 1, "task:t:title": 1},
         "projection": {"tasks": {"t": {"notes": N2, "notes_versions": ["$A.4"], "conflicts": []}}, "copies": []}},
        {"exchange": ["A", "B"]},
        {"check": "B", "versions": {"task:t:notes": 1}, "projection": {"tasks": {"t": {"notes": N2, "notes_versions": ["$A.4"]}}}},
        {"on": "C", "ops": [task("t", notes=text(NC, "$A.2"))]},
        {"check": "C", "projection": {"tasks": {"t": {"notes": NC, "notes_versions": ["$C.1"]}}}},
        {"exchange_all": True},
        {"check": "C", "versions": {"task:t:notes": 2}, "note": "C delivered the checkpoint: A.2 and A.3 went; A.4 and C.1 stay"},
    ],
    {"converged": True, "projection": {
        "tasks": {"t": {"notes": NC, "notes_versions": ["$C.1"], "conflicts": [mark("$A.4", KG, ["notes"])]},
                  KG: {"notes": N2, "notes_versions": ["$A.4"], "conflicts": [mark("$A.4", "t", ["notes"])]}},
        "copies": [{"id": KG, "original": "t", "root": "$A.4", "fields": ["notes"], "materialized": False, "visible": True}],
        "members": [A, B]}})

M0, M1, M2, M3 = "one\n", "one\ntwo\n", "one\ntwo\nthree\n", "one\ntwo\nthree\nfour\n"

vec("gc02-members-and-retire", ["GC-1", "SY45", "SY46", "§4.6", "§12.8"],
    "Three members. B acks A's edits, C never writes again, so nothing is stable at A. A retires C (\"Remove device\"): C no longer "
    "holds back GC, and the cut is A.4. C's later edit (based on what it saw, A.4) is still delivered everywhere and merges normally.",
    replicas(A=(A, [at(1), at(3), at(4), at(5), at(9), at(10)]), B=(B, [at(2), at(7)]), C=(C, [at(2), at(12)])),
    [
        {"on": "A", "ops": [HELLO]},
        {"on": "B", "ops": [HELLO]},
        {"on": "C", "ops": [HELLO]},
        {"exchange_all": True},
        {"on": "A", "ops": [create_task("t", "T", at(3), notes=M0)]},
        {"on": "A", "ops": [task("t", notes=text(M1, "$A.2"))]},
        {"on": "A", "ops": [task("t", notes=text(M2, "$A.3"))]},
        {"exchange_all": True},
        {"ack": "B", "expect": True},
        {"ack": "A", "expect": False, "note": "A has seen no other device's change with ops"},
        {"exchange_all": True},
        {"checkpoint": "A", "expect": {"cuts": [], "absent": 0}, "note": "C's last change is its hello"},
        {"on": "A", "ops": [{"op": "retire", "device": C}]},
        {"checkpoint": "A", "expect": {"cuts": [["task", "t", "notes", "$A.4"]], "absent": 2}},
        {"check": "A", "versions": {"task:t:notes": 1}, "projection": {"members": [A, B]}},
        {"exchange_all": True},
        {"on": "C", "ops": [task("t", notes=text(M3, "$A.4"))]},
        {"exchange_all": True},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"notes": M3, "notes_versions": ["$C.2"], "conflicts": []}}, "copies": [], "members": [A, B]}})

P0, P1, Q0, Q1 = "p0\n", "p0\np1\n", "q0\n", "q0\nq1\n"

vec("gc03-concurrent-checkpoints-snapshot-prune", ["GC-2", "GC-4", "§12.7", "§12.8", "§3.4"],
    "A and B write concurrent checkpoints (the same cuts, different changes); in either order the absent versions are the union. D took a "
    "snapshot before the checkpoints: when A joins D's snapshot, the versions it brings back are absent again (the checkpoints are in A's "
    "state). A then drops every held body that every member's latest change covers, its own included (8 of 10: its checkpoint A.5 is not "
    "in B's past yet, and B's checkpoint B.5 is not in A's). E, a new replica, gets the "
    "pruned part from A as a snapshot and the rest as changes. Every replica ends equal.",
    replicas(A=(A, [at(1), at(3), at(4), at(8), at(10)]), B=(B, [at(2), at(3), at(5), at(8), at(11)]), D=(D, []), E=(E, [])),
    [
        {"on": "A", "ops": [HELLO]},
        {"on": "B", "ops": [HELLO]},
        {"exchange": ["A", "B"]},
        {"on": "A", "ops": [create_task("t", "T", at(3), notes=P0)]},
        {"on": "A", "ops": [task("t", notes=text(P1, "$A.2"))]},
        {"on": "B", "ops": [create_task("u", "U", at(3), notes=Q0)]},
        {"on": "B", "ops": [task("u", notes=text(Q1, "$B.2"))]},
        {"exchange": ["A", "B"]},
        {"snapshot": {"from": "A", "to": "D"}},
        {"ack": "A", "expect": True},
        {"ack": "B", "expect": True},
        {"exchange": ["A", "B"]},
        {"checkpoint": "A", "expect": {"cuts": [["task", "t", "notes", "$A.3"], ["task", "u", "notes", "$B.3"]], "absent": 2}},
        {"checkpoint": "B", "expect": {"cuts": [["task", "t", "notes", "$A.3"], ["task", "u", "notes", "$B.3"]], "absent": 2},
         "note": "concurrent with A.5"},
        {"exchange": ["A", "B"]},
        {"check": "A", "versions": {"task:t:notes": 1, "task:u:notes": 1}},
        {"snapshot": {"from": "D", "to": "A"}, "note": "D's state still holds A.2 and B.2"},
        {"check": "A", "versions": {"task:t:notes": 1, "task:u:notes": 1}, "held": 10},
        {"prune": "A", "expect": 8, "note": "A.1-A.4 and B.1-B.4 are in both B.5's past and A.5's; A.5 is not in B.5's, B.5 not in A.5's"},
        {"check": "A", "held": 2, "delivered": 10},
        {"exchange": ["A", "E"], "note": "E lacks pruned changes: A sends its snapshot first, then A.5"},
        {"check": "E", "delivered": 10, "versions": {"task:t:notes": 1, "task:u:notes": 1},
         "projection": {"tasks": {"t": {"notes": P1}, "u": {"notes": Q1}}}},
        {"exchange_all": True},
        {"check": "D", "versions": {"task:t:notes": 1, "task:u:notes": 1}},
    ],
    {"converged": True, "projection": {"tasks": {"t": {"notes": P1, "notes_versions": ["$A.3"]}, "u": {"notes": Q1, "notes_versions": ["$B.3"]}},
                                       "copies": [], "members": [A, B]}})

os.makedirs(OUT, exist_ok=True)
for v in vectors:
    path = os.path.join(OUT, f"{v['name']}.json")
    if os.path.exists(path):
        old = json.load(open(path))
        if "state" in old.get("final", {}):
            v["final"]["state"] = old["final"]["state"]
    with open(path, "w") as f:
        json.dump(v, f, indent=2, ensure_ascii=False)
        f.write("\n")
print(len(vectors), "vectors")
