#!/usr/bin/env python3
"""Writes conformance/pure/*.json.

Expected values: hashes, cids, base64 and derived ids are computed here with hashlib/base64 (independently of the
Rust code); every other expectation is written by hand below, with the reasoning next to it.
"""
import base64, hashlib, json, sys, os

OUT = sys.argv[1]
D1 = "0000000000000001"


def st(l, c=0, dev=D1):
    return f"{l:012x}-{c:04x}-{dev}"


def canon(v):
    return json.dumps(v, sort_keys=True, separators=(",", ":"), ensure_ascii=False)


def cid_of(env):
    h = {k: env[k] for k in ["v", "device", "dseq", "prev", "deps", "hlc", "enc"]}
    h["body"] = base64.b64encode(canon(env["body"]).encode()).decode()
    return hashlib.sha256(canon(h).encode()).hexdigest()[:32], h["body"]


def uuid8(s):
    b = bytearray(hashlib.sha256(s.encode()).digest()[:16])
    b[6] = (b[6] & 0x0F) | 0x80
    b[8] = (b[8] & 0x3F) | 0x80
    x = b.hex()
    return f"{x[0:8]}-{x[8:12]}-{x[12:16]}-{x[16:20]}-{x[20:32]}"


def write(name, rules, description, cases):
    with open(os.path.join(OUT, f"{name}.json"), "w") as f:
        json.dump({"name": name, "rules": rules, "description": description, "cases": cases}, f, indent=2, ensure_ascii=False)
        f.write("\n")


PT = 1794737730123  # 2026-11-15T10:15:30.123Z = 0x01a1deb4724b (spec §11.1 erratum)
assert f"{PT:012x}" == "01a1deb4724b"
DEV = "9f3e1a2b3c4d5e6f"
MAXL = (1 << 48) - 1

hlc = [
    {"fn": "hlcLocal", "note": "pt ahead of the clock: (pt, 0)",
     "input": {"hlc": {"l": 0, "c": 0}, "pt": "2026-11-15T10:15:30.123Z", "device": DEV},
     "expect": {"stamp": st(PT, 0, DEV), "hlc": {"l": PT, "c": 0}}},
    {"fn": "hlcLocal", "note": "same millisecond: the counter moves",
     "input": {"hlc": {"l": PT, "c": 0}, "pt": PT, "device": DEV},
     "expect": {"stamp": st(PT, 1, DEV), "hlc": {"l": PT, "c": 1}}},
    {"fn": "hlcLocal", "note": "physical time behind the clock",
     "input": {"hlc": {"l": PT, "c": 5}, "pt": PT - 1000, "device": DEV},
     "expect": {"stamp": st(PT, 6, DEV), "hlc": {"l": PT, "c": 6}}},
    {"fn": "hlcLocal", "note": "SY21: a counter past 0xffff moves l on by one millisecond",
     "input": {"hlc": {"l": PT, "c": 65535}, "pt": PT, "device": DEV},
     "expect": {"stamp": st(PT + 1, 0, DEV), "hlc": {"l": PT + 1, "c": 0}}},
    {"fn": "hlcLocal", "note": "the end of the 48-bit range",
     "input": {"hlc": {"l": MAXL, "c": 65535}, "pt": 0, "device": DEV},
     "expect": {"error": "CLOCK_EXHAUSTED"}},
    {"fn": "hlcReceive", "note": "remote l ahead: l = m.l, c = m.c + 1",
     "input": {"hlc": {"l": 100, "c": 3}, "m": st(200, 2), "pt": 150}, "expect": {"hlc": {"l": 200, "c": 3}}},
    {"fn": "hlcReceive", "note": "equal l: c = max(c, m.c) + 1",
     "input": {"hlc": {"l": 200, "c": 5}, "m": st(200, 2), "pt": 100}, "expect": {"hlc": {"l": 200, "c": 6}}},
    {"fn": "hlcReceive", "note": "physical time ahead of both: (pt, 0)",
     "input": {"hlc": {"l": 100, "c": 3}, "m": st(90, 9), "pt": 500}, "expect": {"hlc": {"l": 500, "c": 0}}},
    {"fn": "hlcReceive", "note": "SY22 bound: m.l > pt + 10 min counts as (pt + 600000, 0)",
     "input": {"hlc": {"l": PT, "c": 0}, "m": st(PT + 700000, 9), "pt": PT}, "expect": {"hlc": {"l": PT + 600000, "c": 1}}},
    {"fn": "hlcReceive", "note": "exactly at the bound: taken as it is",
     "input": {"hlc": {"l": PT, "c": 0}, "m": st(PT + 600000, 9), "pt": PT}, "expect": {"hlc": {"l": PT + 600000, "c": 10}}},
    {"fn": "hlcReceive", "note": "counter overflow on receive moves l",
     "input": {"hlc": {"l": 200, "c": 65535}, "m": st(200, 65535), "pt": 0}, "expect": {"hlc": {"l": 201, "c": 0}}},
    {"fn": "hlcCompare", "input": {"a": st(1, 9, "ffffffffffffffff"), "b": st(2, 0, D1)}, "expect": -1},
    {"fn": "hlcCompare", "input": {"a": st(2, 1, D1), "b": st(2, 0, "ffffffffffffffff")}, "expect": 1},
    {"fn": "hlcCompare", "note": "SY20: the device id breaks a tie", "input": {"a": st(2, 0, "aaaaaaaaaaaaaaaa"), "b": st(2, 0, "bbbbbbbbbbbbbbbb")}, "expect": -1},
    {"fn": "hlcCompare", "input": {"a": st(2, 0, D1), "b": st(2, 0, D1)}, "expect": 0},
]
write("hlc", ["SY20", "SY21", "SY22"], "Hybrid logical clock: local events, receive with the 10-minute bound and counter overflow, stamp order.", hlc)

frac = [
    {"fn": "fracBetween", "input": {"a": None, "b": None}, "expect": "a0"},
    {"fn": "fracBetween", "input": {"a": "a0", "b": None}, "expect": "a1"},
    {"fn": "fracBetween", "input": {"a": None, "b": "a0"}, "expect": "Zz"},
    {"fn": "fracBetween", "input": {"a": "a0", "b": "a1"}, "expect": "a0V"},
    {"fn": "fracBetween", "input": {"a": "a0V", "b": "a1"}, "expect": "a0l"},
    {"fn": "fracBetween", "input": {"a": "a0", "b": "a0V"}, "expect": "a0G"},
    {"fn": "fracBetween", "input": {"a": "a1V", "b": "a2"}, "expect": "a1l"},
    {"fn": "fracBetween", "note": "a >= b is an error (FK-1: no swap)", "input": {"a": "a1", "b": "a0"}, "expect": {"error": True}},
    {"fn": "fracBetween", "input": {"a": "a0", "b": "a0"}, "expect": {"error": True}},
    {"fn": "fracBetween", "note": "invalid key: a trailing zero digit", "input": {"a": "a0V0", "b": None}, "expect": {"error": True}},
    {"fn": "fracNBetween", "note": "the erratum of §19.1", "input": {"a": "a0", "b": "a1", "n": 2}, "expect": ["a0G", "a0V"]},
    {"fn": "fracNBetween", "input": {"a": None, "b": None, "n": 5}, "expect": ["a0", "a1", "a2", "a3", "a4"]},
    {"fn": "fracNBetween", "input": {"a": None, "b": "a0", "n": 2}, "expect": ["Zy", "Zz"]},
    {"fn": "fracNBetween", "input": {"a": "a0", "b": "a1", "n": 1}, "expect": ["a0V"]},
    {"fn": "fracNBetween", "input": {"a": None, "b": None, "n": 0}, "expect": []},
    {"fn": "fracNBetween", "input": {"a": "a1", "b": "a0", "n": 2}, "expect": {"error": True}},
]
write("frac", ["FK-1"], "Fractional keys (rocicorp/fractional-indexing 4.0.0); every value is in core/tests/data/frac-rocicorp-4.0.0.json.", frac)

reorder = [
    {"fn": "reorderKeep", "note": "one drag of one item is one new key", "input": {"keys": ["a3", "a0", "a1", "a2"]}, "expect": ["Zz", None, None, None]},
    {"fn": "reorderKeep", "note": "duplicate keys: only one is kept; a missing key is re-keyed with its neighbour run",
     "input": {"keys": ["a0", "a0", None, "a1"]}, "expect": [None, "a0G", "a0V", None]},
    {"fn": "reorderKeep", "note": "tie-break: len = [1,1,2,2], the chain ends at index 2 (a3), its predecessor is index 0 (a2)",
     "input": {"keys": ["a2", "a0", "a3", "a1"]}, "expect": [None, "a2V", None, "a4"]},
    {"fn": "reorderKeep", "input": {"keys": [None, None]}, "expect": ["a0", "a1"]},
    {"fn": "reorderKeep", "note": "an empty list is a no-op", "input": {"keys": []}, "expect": []},
    {"fn": "reorderKeep", "note": "already in order: nothing re-keyed", "input": {"keys": ["a0", "a0V", "a1"]}, "expect": [None, None, None]},
]
write("reorder-keep", ["FK-3"], "FK-3: which items keep their key after a reorder (null) and the new keys of the others.", reorder)

d3 = [
    {"fn": "diff3Merge", "note": "edits two lines apart", "input": {"base": "a\nb\nc\n", "a": "A\nb\nc\n", "b": "a\nb\nC\n"}, "expect": {"clean": "A\nb\nC\n"}},
    {"fn": "diff3Merge", "note": "the same line changed differently", "input": {"base": "a\nb\nc\n", "a": "a\nX\nc\n", "b": "a\nY\nc\n"}, "expect": {"conflict": True}},
    {"fn": "diff3Merge", "note": "false conflict: the same edit", "input": {"base": "a\nb\nc\n", "a": "a\nX\nc\n", "b": "a\nX\nc\n"}, "expect": {"clean": "a\nX\nc\n"}},
    {"fn": "diff3Merge", "note": "adjacent edits touch in the base: a conflict (pinned)", "input": {"base": "a\nb\nc\n", "a": "a\nB\nc\n", "b": "a\nb\nC\n"}, "expect": {"conflict": True}},
    {"fn": "diff3Merge", "note": "only one side changed", "input": {"base": "a\nb\n", "a": "a\nb\n", "b": "a\nb\nc\n"}, "expect": {"clean": "a\nb\nc\n"}},
    {"fn": "diff3Merge", "note": "two inserts at the same place", "input": {"base": "a\n", "a": "a\nx\n", "b": "a\ny\n"}, "expect": {"conflict": True}},
    {"fn": "diff3Merge", "note": "two creations with no common version (base \"\") and equal texts", "input": {"base": "", "a": "x\n", "b": "x\n"}, "expect": {"clean": "x\n"}},
    {"fn": "diff3Merge", "input": {"base": "", "a": "x\n", "b": "y\n"}, "expect": {"conflict": True}},
    {"fn": "diff3Merge", "note": "CJK lines", "input": {"base": "買牛奶\n買蛋\n買麵包\n", "a": "買牛奶 兩瓶\n買蛋\n買麵包\n", "b": "買牛奶\n買蛋\n買麵包 全麥\n"}, "expect": {"clean": "買牛奶 兩瓶\n買蛋\n買麵包 全麥\n"}},
]
write("diff3", ["TX5"], "diff3 on lines as rules version 1 pins it. The runner also merges every case with a and b swapped and requires the same result (clean merges are symmetric).", d3)

# ids: cids of fixed envelopes, split ids.
e1 = {"v": 1, "device": DEV, "dseq": 1, "prev": None, "deps": [], "hlc": st(PT, 0, DEV), "enc": "json-v1", "body": {"rules": 1, "ops": [{"op": "hello"}]}}
c1, b1 = cid_of(e1)
e2 = {"v": 1, "device": DEV, "dseq": 2, "prev": c1, "deps": [["aaaaaaaaaaaaaaaa", 17, "c4ca4238a0b923820dcc509a6f75849b"]], "hlc": st(PT + 5000, 0, DEV), "enc": "json-v1",
      "body": {"rules": 1, "ops": [{"op": "set", "t": "task", "id": "0193a1b2", "v": {"notes": {"text": "2 litres\noat", "base": [st(PT, 0, DEV)]}, "updated_at": "2026-11-15T10:15:35.123Z"}},
                                   {"op": "pos", "list": "inbox", "et": "task", "eid": "0193a1b2", "v": "a0V"}]}}
c2, b2 = cid_of(e2)
e3 = dict(e2, body={"rules": 1, "ops": [{"op": "set", "t": "task", "id": "中文", "v": {"title": {"text": "買牛奶 \"2\"\n", "base": []}}}]})
c3, b3 = cid_of(e3)
ver = "0193a1b2c3d4-0000-bbbbbbbbbbbbbbbb"
ids = [
    {"fn": "cid", "note": "a hello as dseq 1", "input": e1, "expect": {"cid": c1, "body": b1}},
    {"fn": "cid", "note": "prev, one dep, a text op and a pos op", "input": e2, "expect": {"cid": c2, "body": b2}},
    {"fn": "cid", "note": "non-ASCII and escaped characters in the body", "input": e3, "expect": {"cid": c3, "body": b3}},
    {"fn": "splitId", "note": "the value derived_id.rs pins", "input": {"original": "0193a1b2-0000-7000-8000-000000000001", "version": ver}, "expect": "701d4af1-6edb-8e80-a871-a0f77e6bbf93"},
    {"fn": "splitId", "input": {"original": "t", "version": st(PT, 3, "aaaaaaaaaaaaaaaa")}, "expect": uuid8(f"stow/split/v1\nt\n{st(PT, 3, 'aaaaaaaaaaaaaaaa')}")},
    {"fn": "splitItemId", "note": "the value derived_id.rs pins", "input": {"copy": "k", "item": "i"}, "expect": "ea60e917-2c04-89e9-a630-bcd497a08ff3"},
]
assert ids[3]["expect"] == uuid8(f"stow/split/v1\n0193a1b2-0000-7000-8000-000000000001\n{ver}")
assert ids[5]["expect"] == uuid8("stow/split-item/v1\nk\ni")
write("ids", ["SY32", "SP20", "SP23"], "Content ids of fixed envelopes (canonical JSON of {v, device, dseq, prev, deps, hlc, enc, body} with the body as base64 of its canonical JSON; SHA-256, first 16 bytes) and derived split ids. Expected values computed with Python hashlib.", ids)

# Text graph.
V = lambda l, parents, text, c=0, dev=D1: [st(l, c, dev), [st(p) if isinstance(p, int) else p for p in parents], text]
five = [V(1, [], "a\nb\nc\nd\ne\n"), V(2, [1], "A\nb\nc\nd\ne\n"), V(3, [1], "a\nb\nC\nd\ne\n"), V(4, [1], "a\nb\nc\nd\nE\n")]
crisscross = [V(1, [], "o\n"), V(2, [1], "a\no\n"), V(3, [1], "o\nb\n"), V(4, [2, 3], "a\no\nb\nm1\n"), V(5, [2, 3], "M2\na\no\nb\n")]
crisscross_conflict = [V(1, [], "o\n"), V(2, [1], "o\na\n"), V(3, [1], "o\nb\n"), V(4, [2, 3], "o\na\nb\n"), V(5, [2, 3], "o\nb\na\n")]
three = [V(1, [], "a\nb\nc\n"), V(2, [1], "a\nb\nX\n"), V(3, [1], "a\nb\nY\n"), V(4, [1], "A\nb\nc\n")]
sides = [V(1, [], "O"), V(2, [1], "A1"), V(4, [1], "B"), V(6, [2], "A2")]
shared_root = [V(1, [], "O"), V(2, [1], "S"), V(3, [2], "S1"), V(4, [2], "S2"), V(5, [1], "W")]
fork = [V(1, [], "O"), V(5, [1], "X"), V(5, [1], "Y")]
text = [
    {"fn": "textMerged", "note": "TX5: three heads folded in stamp order, all clean", "input": {"field": "notes", "versions": five, "set": [st(2), st(3), st(4)]}, "expect": {"clean": "A\nb\nC\nd\nE\n"}},
    {"fn": "textMerged", "note": "a conflict anywhere in the fold is a conflict", "input": {"field": "notes", "versions": three, "set": [st(2), st(3), st(4)]}, "expect": {"conflict": True}},
    {"fn": "textMerged", "note": "TX5 for titles: clean only when equal (SP8)", "input": {"field": "title", "versions": [V(1, [], "O"), V(2, [1], "T"), V(3, [1], "T")], "set": [st(2), st(3)]}, "expect": {"clean": "T"}},
    {"fn": "textMerged", "input": {"field": "title", "versions": sides, "set": [st(4), st(6)]}, "expect": {"conflict": True}},
    {"fn": "textMerged", "note": "TX6", "input": {"field": "notes", "versions": five, "set": [st(3)]}, "expect": {"clean": "a\nb\nC\nd\ne\n"}},
    {"fn": "textBase", "note": "TX3/TX4: criss-cross merge, MCA of size 2 merged cleanly", "input": {"versions": crisscross, "x": [st(4)], "y": [st(5)]}, "expect": {"mca": [st(2), st(3)], "base": "a\no\nb\n"}},
    {"fn": "textBase", "note": "TX4: an MCA that does not merge gives its greatest-stamp element's text", "input": {"versions": crisscross_conflict, "x": [st(4)], "y": [st(5)]}, "expect": {"mca": [st(2), st(3)], "base": "o\nb\n"}},
    {"fn": "textBase", "note": "TX4: no common version, base \"\"", "input": {"versions": [V(1, [], "x\n"), V(2, [], "y\n")], "x": [st(1)], "y": [st(2)]}, "expect": {"mca": [], "base": ""}},
    {"fn": "textBase", "note": "one side an ancestor of the other", "input": {"versions": five, "x": [st(1)], "y": [st(2)]}, "expect": {"mca": [st(1)], "base": "a\nb\nc\nd\ne\n"}},
    {"fn": "textPartition", "note": "SP2/SP3: three heads, a clean one absorbed into the winner group, a conflicting one loses",
     "input": {"field": "notes", "versions": three, "heads": [st(2), st(3), st(4)]},
     "expect": {"order": [st(4), st(3), st(2)], "winners": [st(3), st(4)], "shown": "A\nb\nY\n", "branches": [{"root": st(2), "heads": [st(2)], "versions": [st(2)]}]}},
    {"fn": "textPartition", "note": "SP6: the side whose first divergent edit is later wins although the other typed last",
     "input": {"field": "title", "versions": sides, "heads": [st(4), st(6)]},
     "expect": {"order": [st(4), st(6)], "winners": [st(4)], "shown": "B", "branches": [{"root": st(2), "heads": [st(6)], "versions": [st(2), st(6)]}]}},
    {"fn": "textPartition", "note": "SP2 recursion and SP5: two losing heads sharing a branch root form one branch",
     "input": {"field": "title", "versions": shared_root, "heads": [st(3), st(4), st(5)]},
     "expect": {"order": [st(5), st(4), st(3)], "winners": [st(5)], "shown": "W", "branches": [{"root": st(2), "heads": [st(3), st(4)], "versions": [st(2), st(3), st(4)]}]}},
    {"fn": "textPartition", "note": "SY42: two versions sharing a stamp after a fork are ordered by text",
     "input": {"field": "title", "versions": fork, "heads": [st(5)]},
     "expect": {"order": [st(5), st(5)], "winners": [st(5)], "shown": "Y", "branches": [{"root": st(5), "heads": [st(5)], "versions": [st(5)]}]}},
]
write("text-graph", ["TX1", "TX2", "TX3", "TX4", "TX5", "TX6", "SP2", "SP3", "SP5", "SP6", "SP8", "SY42"],
      "The text version graph. Versions are [stamp, [parent stamps], text]; a parent stamp names every version with that stamp. Results list stamps in node order (stamp, then text).", text)
print("ok", c1, c2, c3)
