//! Runner for the conformance vectors (`conformance/` at the repository root), per that folder's README:
//! the pure-function vectors in `pure/` and the merge vectors in `sync/`. It fails on a missing or an unexpected
//! file, on an unknown step kind, function or key, on a clock or id value left over or one too many, and on
//! any expectation that differs.
//!
//! `STOW_SYNC_REGEN=1` rewrites each converged merge vector's `final.state` with the state the engine reached
//! (used once to write the files; the projection expectations are written by hand and never regenerated);
//! `STOW_SYNC_REGEN=<vector name>` rewrites that vector's only.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use stow_todo::change::{Body, Cut, Envelope, Op, base64_encode};
use stow_todo::derived_id::{split_copy_id, split_item_id};
use stow_todo::diff3::{self, Merge};
use stow_todo::frac::{generate_key_between, generate_n_keys_between};
use stow_todo::hlc::{DeviceId, Hlc, Stamp};
use stow_todo::instant::parse_instant;
use stow_todo::order::reorder_keys;
use stow_todo::register::{TextField, canonical_json};
use stow_todo::replica::{HeldStatus, Replica};
use stow_todo::text::{Graph, Merger, Node};
use stow_todo::transport::{FolderOpts, FolderSim, Partial, RelayOpts, RelaySim, exchange_direct, publish_folder, read_folder, sync_relay};
use serde_json::{Map, Value, json};

const PURE: [&str; 6] = ["hlc", "frac", "reorder-keep", "diff3", "ids", "text-graph"];
const SYNC: [&str; 49] = [
    "gc01-checkpoint",
    "gc02-members-and-retire",
    "gc03-concurrent-checkpoints-snapshot-prune",
    "gc04-cut-below-a-receive-bounded-descendant",
    "gc05-paged-checkpoint",
    "gc06-paged-prune",
    "sp01-title-split",
    "sp02-notes-clean-merge",
    "sp03-false-conflict",
    "sp04-overlap-split",
    "sp05-title-and-notes-one-copy",
    "sp06-three-heads-fold",
    "sp07-winner-by-side-root",
    "sp08-split-vs-delete-unaware",
    "sp09-split-vs-purge",
    "sp10-redirect-unaware-device-continues",
    "sp11-nested-splits",
    "sp12-copy-overlay-and-materialize",
    "sp13-copy-order-in-lists",
    "sp14-copy-checklist-tags",
    "sp15-marks",
    "sp16-absorb",
    "sp17-converted-copy-redirect",
    "sp18-nested-copy-materialized-alone",
    "sp19-copy-taken-out-of-a-list",
    "sp20-purged-copy-stays-gone",
    "sp21-shared-stamp-handed-branch",
    "sy01-different-registers",
    "sy02-concurrent-same-register",
    "sy03-bk1-group",
    "sy04-tags-add-remove",
    "sy05-causal-lww-beats-future-stamp",
    "sy06-trash-vs-edit",
    "sy07-purge-wins",
    "sy08-repairs-at-read-time",
    "sy10-rollover-display",
    "sy13-unknown-register",
    "sy14-rules-99-held",
    "sy15-conversion-retarget",
    "sy16-section-conversion",
    "sy17-two-purges-successors",
    "sy19-fork-restore",
    "sy20-dedup-and-buffer",
    "sy21-summary-stops-at-a-gap",
    "sy22-later-plain-purge-beats-a-conversion",
    "sy23-project-notes-divider-nested",
    "sy24-retargeted-title-vs-a-later-rename",
    "sy25-snapshot-releases-the-buffer",
    "sy26-split-seal-part-way",
];

fn dir() -> PathBuf {
    if let Ok(d) = std::env::var("STOW_SYNC_VECTOR_DIR") {
        return PathBuf::from(d);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../conformance")
}

fn read(path: &Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn check_manifest(sub: &str, names: &[&str]) {
    let mut found: BTreeSet<String> = BTreeSet::new();
    for e in std::fs::read_dir(dir().join(sub)).unwrap_or_else(|e| panic!("{sub}: {e}")) {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        let stem = name.strip_suffix(".json").unwrap_or_else(|| panic!("{sub}/{name}: not a .json file"));
        found.insert(stem.to_string());
    }
    let want: BTreeSet<String> = names.iter().map(|s| s.to_string()).collect();
    assert_eq!(found, want, "{sub}: files differ from the manifest");
}

fn keys_exactly(o: &Map<String, Value>, allowed: &[&str], required: &[&str], ctx: &str) {
    for k in o.keys() {
        assert!(allowed.contains(&k.as_str()), "{ctx}: unknown key {k:?}");
    }
    for k in required {
        assert!(o.contains_key(*k), "{ctx}: missing key {k:?}");
    }
}

/// Subset match: every key of an expected object must match; arrays must have the same
/// length and match in order.
fn mismatch(expected: &Value, actual: &Value, path: &str) -> Option<String> {
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => e.iter().find_map(|(k, v)| match a.get(k) {
            None => Some(format!("{path}.{k}: missing in {actual}")),
            Some(x) => mismatch(v, x, &format!("{path}.{k}")),
        }),
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                return Some(format!("{path}: expected {} items, got {}: {actual}", e.len(), a.len()));
            }
            e.iter().zip(a).enumerate().find_map(|(i, (x, y))| mismatch(x, y, &format!("{path}[{i}]")))
        }
        (e, a) if e == a => None,
        (e, a) => Some(format!("{path}: expected {e}, got {a}")),
    }
}

// ---------------------------------------------------------------- pure

fn stamp(v: &Value) -> Stamp {
    Stamp::parse(v.as_str().expect("stamp string")).unwrap_or_else(|| panic!("bad stamp {v}"))
}

fn ms(v: &Value) -> u64 {
    match v {
        Value::String(s) => parse_instant(s).expect("instant") as u64,
        n => n.as_u64().expect("ms"),
    }
}

fn graph_of(versions: &Value) -> (Graph, BTreeMap<String, Vec<usize>>) {
    let vs = versions.as_array().expect("versions");
    let mut by_stamp: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, v) in vs.iter().enumerate() {
        by_stamp.entry(v[0].as_str().unwrap().to_string()).or_default().push(i);
    }
    let nodes = vs
        .iter()
        .map(|v| Node {
            stamp: stamp(&v[0]),
            text: v[2].as_str().unwrap().to_string(),
            parents: v[1].as_array().unwrap().iter().flat_map(|p| by_stamp.get(p.as_str().unwrap()).cloned().unwrap_or_default()).collect(),
        })
        .collect();
    (Graph::new(nodes), by_stamp)
}

fn node_set(by: &BTreeMap<String, Vec<usize>>, v: &Value) -> Vec<usize> {
    v.as_array().unwrap().iter().flat_map(|s| by.get(s.as_str().unwrap()).cloned().unwrap_or_else(|| panic!("unknown version {s}"))).collect()
}

fn stamps_of(g: &Graph, ns: impl IntoIterator<Item = usize>) -> Value {
    Value::Array(ns.into_iter().map(|n| json!(g.node(n).stamp.to_string())).collect())
}

fn field(v: &Value) -> TextField {
    TextField::parse(v.as_str().unwrap_or("notes")).expect("field")
}

fn run_pure_case(fname: &str, input: &Value) -> Value {
    let i = input.as_object().expect("input object");
    match fname {
        "hlcLocal" => {
            keys_exactly(i, &["hlc", "pt", "device"], &["hlc", "pt", "device"], fname);
            let mut h = Hlc { l: i["hlc"]["l"].as_u64().unwrap(), c: i["hlc"]["c"].as_u64().unwrap() as u16 };
            match h.local(ms(&i["pt"]), DeviceId::parse(i["device"].as_str().unwrap()).unwrap()) {
                Ok(s) => json!({ "stamp": s.to_string(), "hlc": { "l": h.l, "c": h.c } }),
                Err(_) => json!({ "error": "CLOCK_EXHAUSTED" }),
            }
        }
        "hlcReceive" => {
            keys_exactly(i, &["hlc", "m", "pt"], &["hlc", "m", "pt"], fname);
            let mut h = Hlc { l: i["hlc"]["l"].as_u64().unwrap(), c: i["hlc"]["c"].as_u64().unwrap() as u16 };
            match h.receive(stamp(&i["m"]), ms(&i["pt"])) {
                Ok(()) => json!({ "hlc": { "l": h.l, "c": h.c } }),
                Err(_) => json!({ "error": "CLOCK_EXHAUSTED" }),
            }
        }
        "hlcCompare" => {
            keys_exactly(i, &["a", "b"], &["a", "b"], fname);
            json!(stamp(&i["a"]).cmp(&stamp(&i["b"])) as i8)
        }
        "fracBetween" => {
            keys_exactly(i, &["a", "b"], &["a", "b"], fname);
            match generate_key_between(i["a"].as_str(), i["b"].as_str()) {
                Ok(k) => json!(k),
                Err(_) => json!({ "error": true }),
            }
        }
        "fracNBetween" => {
            keys_exactly(i, &["a", "b", "n"], &["a", "b", "n"], fname);
            match generate_n_keys_between(i["a"].as_str(), i["b"].as_str(), i["n"].as_u64().unwrap() as usize) {
                Ok(k) => json!(k),
                Err(_) => json!({ "error": true }),
            }
        }
        "reorderKeep" => {
            keys_exactly(i, &["keys"], &["keys"], fname);
            let keys: Vec<Option<&str>> = i["keys"].as_array().unwrap().iter().map(Value::as_str).collect();
            json!(reorder_keys(&keys).expect("valid keys"))
        }
        "diff3Merge" => {
            keys_exactly(i, &["base", "a", "b"], &["base", "a", "b"], fname);
            let (o, a, b) = (i["base"].as_str().unwrap(), i["a"].as_str().unwrap(), i["b"].as_str().unwrap());
            let r = diff3::merge(o, a, b);
            // Clean merges are symmetric in a and b (pinned here on every case).
            let swapped = diff3::merge(o, b, a);
            match (r, swapped) {
                (Merge::Clean(x), Merge::Clean(y)) => {
                    assert_eq!(x, y, "diff3 clean merge not symmetric for {input}");
                    json!({ "clean": x })
                }
                (Merge::Conflict(_), Merge::Conflict(_)) => json!({ "conflict": true }),
                _ => panic!("diff3 conflicts in one direction only for {input}"),
            }
        }
        "cid" => {
            keys_exactly(i, &["v", "device", "dseq", "prev", "deps", "hlc", "enc", "body"], &["v", "device", "dseq", "prev", "deps", "hlc", "enc", "body"], fname);
            let mut env = i.clone();
            env.insert("body".into(), json!(base64_encode(canonical_json(&i["body"]).as_bytes())));
            let bytes = canonical_json(&Value::Object(env.clone()));
            let cid = stow_todo::change::Cid::of(bytes.as_bytes());
            env.insert("cid".into(), json!(cid.to_string()));
            Envelope::from_json(&Value::Object(env)).expect("a valid envelope");
            json!({ "cid": cid.to_string(), "body": base64_encode(canonical_json(&i["body"]).as_bytes()) })
        }
        "splitId" => {
            keys_exactly(i, &["original", "version"], &["original", "version"], fname);
            json!(split_copy_id(i["original"].as_str().unwrap(), stamp(&i["version"])))
        }
        "splitItemId" => {
            keys_exactly(i, &["copy", "item"], &["copy", "item"], fname);
            json!(split_item_id(i["copy"].as_str().unwrap(), i["item"].as_str().unwrap()))
        }
        "textMerged" => {
            keys_exactly(i, &["field", "versions", "set"], &["field", "versions", "set"], fname);
            let (g, by) = graph_of(&i["versions"]);
            match Merger::new(&g, field(&i["field"])).merged(&node_set(&by, &i["set"])) {
                Some(t) => json!({ "clean": t }),
                None => json!({ "conflict": true }),
            }
        }
        "textBase" => {
            keys_exactly(i, &["versions", "x", "y"], &["versions", "x", "y"], fname);
            let (g, by) = graph_of(&i["versions"]);
            let m = Merger::new(&g, TextField::Notes);
            json!({ "mca": stamps_of(&g, g.mca(&node_set(&by, &i["x"]), &node_set(&by, &i["y"]))), "base": m.base(&node_set(&by, &i["x"]), &node_set(&by, &i["y"])) })
        }
        "textPartition" => {
            keys_exactly(i, &["field", "versions", "heads"], &["field", "versions", "heads"], fname);
            let (g, by) = graph_of(&i["versions"]);
            let heads = node_set(&by, &i["heads"]);
            assert_eq!(g.heads(heads.iter().copied()).len(), heads.len(), "textPartition: heads must be an antichain");
            let p = Merger::new(&g, field(&i["field"])).partition(&heads);
            json!({
                "order": stamps_of(&g, p.order.iter().copied()),
                "winners": stamps_of(&g, p.winners.iter().copied()),
                "shown": p.shown,
                "branches": p.branches.iter().map(|b| json!({
                    "root": g.node(b.root).stamp.to_string(),
                    "heads": stamps_of(&g, b.heads.iter().copied()),
                    "versions": stamps_of(&g, b.versions.iter()),
                })).collect::<Vec<_>>(),
            })
        }
        other => panic!("unknown pure function {other:?}"),
    }
}

#[test]
fn pure_vectors() {
    check_manifest("pure", &PURE);
    let mut n = 0;
    for name in PURE {
        let v = read(&dir().join("pure").join(format!("{name}.json")));
        let o = v.as_object().unwrap();
        keys_exactly(o, &["name", "rules", "description", "cases"], &["name", "rules", "cases"], name);
        assert_eq!(o["name"], json!(name));
        for (k, case) in o["cases"].as_array().unwrap().iter().enumerate() {
            let c = case.as_object().unwrap();
            keys_exactly(c, &["fn", "input", "expect", "note"], &["fn", "input", "expect"], &format!("{name}[{k}]"));
            let got = run_pure_case(c["fn"].as_str().unwrap(), &c["input"]);
            assert_eq!(got, c["expect"], "{name}[{k}] {}: {}", c["fn"], c["input"]);
            n += 1;
        }
    }
    println!("sync pure vectors: {n} cases");
}

// ---------------------------------------------------------------- merge vectors

struct Rep {
    r: Option<Replica>,
    clock: Vec<Value>,
    used_clock: usize,
    ids: Vec<Value>,
    used_ids: usize,
    last_pt: u64,
    /// Paged compaction: the cuts a `checkpoint_pages` scan found that are not written yet.
    pending: Vec<Cut>,
}

struct Run {
    name: String,
    reps: BTreeMap<String, Rep>,
    /// Placeholder table: `$X.n` / `#X.n` and `$name` / `#name`.
    names: BTreeMap<String, String>,
    authored: BTreeMap<String, usize>,
    pool: BTreeMap<String, Envelope>,
    relay: RelaySim,
    folder: FolderSim,
}

impl Run {
    fn ctx(&self, k: usize) -> String {
        format!("{} step {k}", self.name)
    }

    fn rep(&mut self, n: &str) -> &mut Replica {
        self.reps.get_mut(n).unwrap_or_else(|| panic!("unknown replica {n}")).r.as_mut().unwrap_or_else(|| panic!("replica {n} not created"))
    }

    fn next_pt(&mut self, n: &str) -> u64 {
        let rep = self.reps.get_mut(n).unwrap();
        let v = rep.clock.get(rep.used_clock).unwrap_or_else(|| panic!("replica {n}: clock asked for one value too many"));
        rep.used_clock += 1;
        rep.last_pt = ms(v);
        rep.last_pt
    }

    fn pt(&self, n: &str) -> u64 {
        self.reps[n].last_pt
    }

    /// Substitutes placeholders in strings and object keys.
    fn subst(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.subst_str(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.subst(x)).collect()),
            Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (self.subst_str(k), self.subst(x))).collect()),
            other => other.clone(),
        }
    }

    fn subst_str(&self, s: &str) -> String {
        if let Some(rest) = s.strip_prefix("=split(").and_then(|r| r.strip_suffix(')')) {
            // The last comma separates the stamp, so the id may itself be a nested `=split(...)`.
            let (id, ver) = rest.rsplit_once(',').unwrap_or_else(|| panic!("bad {s}"));
            return split_copy_id(&self.subst_str(id), Stamp::parse(&self.subst_str(ver)).unwrap_or_else(|| panic!("bad {s}")));
        }
        if let Some(rest) = s.strip_prefix("=item(").and_then(|r| r.strip_suffix(')')) {
            // `=item(<original>,<root stamp>,<item>)`: the item's copy on `=split(<original>,<root stamp>)`.
            let (head, item) = rest.rsplit_once(',').unwrap_or_else(|| panic!("bad {s}"));
            let copy = self.subst_str(&format!("=split({head})"));
            return split_item_id(&copy, item);
        }
        if (s.starts_with('$') || s.starts_with('#')) && s.len() > 1 {
            return self.names.get(s).cloned().unwrap_or_else(|| panic!("unknown placeholder {s}"));
        }
        s.to_string()
    }

    fn record(&mut self, who: &str, env: &Envelope) {
        let n = self.authored.entry(who.to_string()).or_default();
        *n += 1;
        let key = format!("{who}.{n}");
        self.names.insert(format!("${key}"), env.hlc.to_string());
        self.names.insert(format!("#{key}"), env.cid.to_string());
        self.pool.insert(key, env.clone());
    }

    fn author(&mut self, who: &str, ops: &Value, rules: u64, k: usize) -> Envelope {
        let ops: Vec<Op> = self
            .subst(ops)
            .as_array()
            .unwrap_or_else(|| panic!("{}: ops", self.ctx(k)))
            .iter()
            .map(|o| Op::from_json(o).unwrap_or_else(|e| panic!("{}: op {o}: {e:?}", self.ctx(k))))
            .collect();
        let pt = self.next_pt(who);
        let env = self.rep(who).author_body(Body { rules, ops }, pt).expect("clock");
        self.record(who, &env);
        env
    }

    fn projection_json(&mut self, who: &str, local_day: Option<&str>) -> Value {
        let mut p = self.rep(who).projection(local_day).to_json();
        // Rows by id, for expectations keyed by id.
        for k in ["tasks", "projects", "sections", "areas", "tags", "checklist_items", "devices"] {
            let by: Map<String, Value> = p[k].as_array().unwrap().iter().map(|r| (r["id"].as_str().unwrap().to_string(), r.clone())).collect();
            p[k] = Value::Object(by);
        }
        p
    }

    /// Expectation on a projection: row collections are objects keyed by id that must list exactly the visible
    /// ids (each row a subset match); every other key is a subset match.
    fn check_projection(&mut self, who: &str, local_day: Option<&str>, expect: &Value, ctx: &str) {
        let got = self.projection_json(who, local_day);
        let expect = self.subst(expect);
        for (k, e) in expect.as_object().unwrap_or_else(|| panic!("{ctx}: projection")) {
            let a = got.get(k).unwrap_or_else(|| panic!("{ctx}: unknown projection key {k}"));
            if let (Value::Object(eo), Value::Object(ao)) = (e, a)
                && ["tasks", "projects", "sections", "areas", "tags", "checklist_items", "devices"].contains(&k.as_str())
            {
                let (ek, ak): (BTreeSet<&String>, BTreeSet<&String>) = (eo.keys().collect(), ao.keys().collect());
                assert_eq!(ek, ak, "{ctx}: {who} visible {k}");
            }
            if let Some(m) = mismatch(e, a, &format!("{who}.{k}")) {
                panic!("{ctx}: {m}");
            }
        }
    }

    fn envelope_from(&self, spec: &Value, ctx: &str) -> Value {
        let o = self.subst(spec);
        let o = o.as_object().unwrap_or_else(|| panic!("{ctx}: envelope"));
        let mut env = o.clone();
        env.remove("name");
        if let Some(body) = o.get("body").filter(|b| b.is_object()) {
            env.insert("body".into(), json!(base64_encode(canonical_json(body).as_bytes())));
        }
        if !env.contains_key("cid") {
            let mut hashed = env.clone();
            hashed.remove("cid");
            env.insert("cid".into(), json!(stow_todo::change::Cid::of(canonical_json(&Value::Object(hashed)).as_bytes()).to_string()));
        }
        Value::Object(env)
    }
}

fn status_name(s: Option<HeldStatus>) -> &'static str {
    match s {
        None => "absent",
        Some(HeldStatus::Buffered) => "buffered",
        Some(HeldStatus::Delivered) => "delivered",
        Some(HeldStatus::Unsupported) => "unsupported",
        Some(HeldStatus::Corrupt) => "corrupt",
    }
}

/// Runs one merge vector; returns how many steps it ran.
fn run_vector(name: &str) -> usize {
    let path = dir().join("sync").join(format!("{name}.json"));
    let mut v = read(&path);
    let o = v.as_object().unwrap().clone();
    keys_exactly(&o, &["name", "rules", "description", "replicas", "steps", "final"], &["name", "rules", "replicas", "steps", "final"], name);
    assert_eq!(o["name"], json!(name));
    let mut run = Run {
        name: name.to_string(),
        reps: BTreeMap::new(),
        names: BTreeMap::new(),
        authored: BTreeMap::new(),
        pool: BTreeMap::new(),
        relay: RelaySim::default(),
        folder: FolderSim::default(),
    };
    for (n, spec) in o["replicas"].as_object().unwrap() {
        let s = spec.as_object().unwrap();
        keys_exactly(s, &["device", "clock", "ids"], &["device", "clock", "ids"], &format!("{name}: replica {n}"));
        let r = s["device"].as_str().map(|d| Replica::new(DeviceId::parse(d).filter(|d| !d.is_derived()).expect("device id")));
        run.reps.insert(
            n.clone(),
            Rep { r, clock: s["clock"].as_array().unwrap().clone(), used_clock: 0, ids: s["ids"].as_array().unwrap().clone(), used_ids: 0, last_pt: 0, pending: Vec::new() },
        );
    }
    let steps = o["steps"].as_array().unwrap().len();
    for (k, step) in o["steps"].as_array().unwrap().iter().enumerate() {
        let ctx = run.ctx(k);
        let s = step.as_object().unwrap_or_else(|| panic!("{ctx}: step"));
        if let Some(who) = s.get("on").and_then(Value::as_str) {
            keys_exactly(s, &["on", "ops", "rules", "expect", "note"], &["on", "ops"], &ctx);
            let rules = s.get("rules").and_then(Value::as_u64).unwrap_or(1);
            let env = run.author(who, &s["ops"], rules, k);
            if let Some(e) = s.get("expect") {
                let got = json!({
                    "dseq": env.dseq,
                    "prev": env.prev.map(|c| c.to_string()),
                    "deps": env.deps.iter().map(|d| json!([d.device.to_string(), d.dseq, d.cid.to_string()])).collect::<Vec<_>>(),
                    "hlc": env.hlc.to_string(),
                    "cid": env.cid.to_string(),
                    "status": status_name(run.rep(who).status(&env.cid)),
                });
                if let Some(m) = mismatch(&run.subst(e), &got, "author") {
                    panic!("{ctx}: {m}");
                }
            }
        } else if let Some(d) = s.get("deliver") {
            keys_exactly(s, &["deliver", "expect", "note"], &["deliver"], &ctx);
            let d = d.as_object().unwrap();
            keys_exactly(d, &["from", "to", "changes", "order"], &["to", "changes"], &ctx);
            let to = d["to"].as_str().unwrap().to_string();
            let mut envs: Vec<Envelope> = match &d["changes"] {
                Value::String(a) if a == "all" => {
                    let from = d["from"].as_str().expect("from").to_string();
                    let summary = run.rep(&to).summary();
                    run.rep(&from).missing_for(&summary).changes
                }
                Value::Array(list) => list.iter().map(|c| run.pool.get(c.as_str().unwrap()).unwrap_or_else(|| panic!("{ctx}: unknown change {c}")).clone()).collect(),
                other => panic!("{ctx}: changes {other}"),
            };
            match d.get("order").and_then(Value::as_str) {
                None | Some("forward") => {}
                Some("reverse") => envs.reverse(),
                Some(x) => panic!("{ctx}: order {x}"),
            }
            let pt = run.pt(&to);
            let rep = run.rep(&to).receive(envs, pt);
            if let Some(e) = s.get("expect") {
                let got = json!({ "stored": rep.stored, "duplicate": rep.duplicate, "delivered": rep.delivered });
                if let Some(m) = mismatch(e, &got, "deliver") {
                    panic!("{ctx}: {m}");
                }
            }
        } else if let Some(pair) = s.get("exchange") {
            keys_exactly(s, &["exchange", "via", "note"], &["exchange"], &ctx);
            let pair: Vec<String> = pair.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
            assert_eq!(pair.len(), 2, "{ctx}");
            let (a, b) = (&pair[0], &pair[1]);
            let (pa, pb) = (run.pt(a), run.pt(b));
            match s.get("via").and_then(Value::as_str).unwrap_or("direct") {
                "direct" => {
                    let mut ra = run.reps.get_mut(a).unwrap().r.take().unwrap();
                    exchange_direct(&mut ra, run.rep(b), pa, pb, &Partial::default());
                    run.reps.get_mut(a).unwrap().r = Some(ra);
                }
                "relay" => {
                    for (w, pt) in [(a, pa), (b, pb), (a, pa)] {
                        let mut r = run.reps.get_mut(w).unwrap().r.take().unwrap();
                        sync_relay(&mut r, &mut run.relay, pt, &RelayOpts::default());
                        run.reps.get_mut(w).unwrap().r = Some(r);
                    }
                }
                "folder" => {
                    for (w, rd, pt) in [(a, b, pb), (b, a, pa)] {
                        publish_folder(run.reps[w].r.as_ref().expect("created"), &mut run.folder);
                        let mut r = run.reps.get_mut(rd).unwrap().r.take().unwrap();
                        read_folder(&mut r, &run.folder, pt, &FolderOpts::default());
                        run.reps.get_mut(rd).unwrap().r = Some(r);
                    }
                }
                x => panic!("{ctx}: via {x}"),
            }
        } else if s.contains_key("exchange_all") {
            keys_exactly(s, &["exchange_all", "note"], &["exchange_all"], &ctx);
            let names: Vec<String> = run.reps.iter().filter(|(_, r)| r.r.is_some()).map(|(n, _)| n.clone()).collect();
            loop {
                let before: Vec<usize> = names.iter().map(|n| run.reps[n].r.as_ref().unwrap().index().len()).collect();
                for i in 0..names.len() {
                    for j in i + 1..names.len() {
                        let (pa, pb) = (run.pt(&names[i]), run.pt(&names[j]));
                        let mut ra = run.reps.get_mut(&names[i]).unwrap().r.take().unwrap();
                        exchange_direct(&mut ra, run.rep(&names[j]), pa, pb, &Partial::default());
                        run.reps.get_mut(&names[i]).unwrap().r = Some(ra);
                    }
                }
                if names.iter().map(|n| run.reps[n].r.as_ref().unwrap().index().len()).collect::<Vec<_>>() == before {
                    break;
                }
            }
        } else if let Some(sn) = s.get("snapshot") {
            keys_exactly(s, &["snapshot", "note"], &["snapshot"], &ctx);
            let (from, to) = (sn["from"].as_str().unwrap().to_string(), sn["to"].as_str().unwrap().to_string());
            let text = canonical_json(&run.rep(&from).snapshot().to_json());
            let snap = stow_todo::snapshot::Snapshot::from_json(&serde_json::from_str(&text).unwrap()).unwrap();
            let pt = run.pt(&to);
            run.rep(&to).join(&snap, pt).unwrap_or_else(|e| panic!("{ctx}: {e}"));
        } else if let Some(inj) = s.get("inject") {
            keys_exactly(s, &["inject", "expect", "note"], &["inject", "expect"], &ctx);
            let to = inj["to"].as_str().unwrap().to_string();
            let env_json = run.envelope_from(&inj["envelope"], &ctx);
            let name_ = inj["envelope"].get("name").and_then(Value::as_str).map(str::to_string);
            let got = match Envelope::from_json(&env_json) {
                Err(e) => json!({ "status": "rejected", "error": e.code() }),
                Ok(env) => {
                    if let Some(n) = &name_ {
                        run.names.insert(format!("${n}"), env.hlc.to_string());
                        run.names.insert(format!("#{n}"), env.cid.to_string());
                        run.pool.insert(n.clone(), env.clone());
                    }
                    let pt = run.pt(&to);
                    let rep = run.rep(&to).receive([env.clone()], pt);
                    let r = run.rep(&to);
                    json!({ "status": status_name(r.status(&env.cid)), "error": r.error(&env.cid), "stored": rep.stored })
                }
            };
            if let Some(m) = mismatch(&s["expect"], &got, "inject") {
                panic!("{ctx}: {m}");
            }
        } else if let Some(c) = s.get("clone") {
            keys_exactly(s, &["clone", "note"], &["clone"], &ctx);
            let (from, as_) = (c["from"].as_str().unwrap().to_string(), c["as"].as_str().unwrap().to_string());
            let copy = run.rep(&from).clone();
            let target = run.reps.get_mut(&as_).unwrap_or_else(|| panic!("{ctx}: declare replica {as_}"));
            assert!(target.r.is_none(), "{ctx}: {as_} already exists (declare it with device null)");
            target.r = Some(copy);
            // The clone continues with the names of the replica it came from.
            let n = run.authored.get(&from).copied().unwrap_or(0);
            run.authored.insert(as_.clone(), n);
            for i in 1..=n {
                for p in ["$", "#"] {
                    let v = run.names[&format!("{p}{from}.{i}")].clone();
                    run.names.insert(format!("{p}{as_}.{i}"), v);
                }
                let e = run.pool[&format!("{from}.{i}")].clone();
                run.pool.insert(format!("{as_}.{i}"), e);
            }
        } else if let Some(who) = s.get("rotate").and_then(Value::as_str) {
            keys_exactly(s, &["rotate", "note"], &["rotate"], &ctx);
            let rep = run.reps.get_mut(who).unwrap();
            let id = rep.ids.get(rep.used_ids).unwrap_or_else(|| panic!("{ctx}: ids asked for one value too many")).clone();
            rep.used_ids += 1;
            let new = DeviceId::parse(id.as_str().unwrap()).expect("device id");
            let pt = run.next_pt(who);
            let before: BTreeSet<_> = run.rep(who).held().keys().copied().collect();
            run.rep(who).rotate(new, pt).unwrap();
            let mut fresh: Vec<Envelope> = run.rep(who).held().values().filter(|e| !before.contains(&e.cid)).cloned().collect();
            fresh.sort_by_key(|e| e.dseq);
            for e in fresh {
                run.record(who, &e);
            }
        } else if let Some(who) = s.get("checkpoint").and_then(Value::as_str) {
            // GC-1 as the author computes it (no threshold); a checkpoint is authored (one clock value) only when it has cuts.
            keys_exactly(s, &["checkpoint", "expect", "note"], &["checkpoint", "expect"], &ctx);
            let (cuts, absent) = run.rep(who).checkpoint_cuts();
            let got = json!({ "cuts": cuts.iter().map(Cut::to_json).collect::<Vec<_>>(), "absent": absent });
            if let Some(m) = mismatch(&run.subst(&s["expect"]), &got, "checkpoint") {
                panic!("{ctx}: {m}");
            }
            if !cuts.is_empty() {
                let pt = run.next_pt(who);
                // The vectors pin a checkpoint's rules version at 3, the version that introduced checkpoints; the engine
                // itself writes `stow_todo::change::RULES`.
                let env = run.rep(who).author_body(Body { rules: 3, ops: vec![Op::Checkpoint { cuts }] }, pt).expect("clock");
                run.record(who, &env);
            }
        } else if let Some(who) = s.get("checkpoint_pages").and_then(Value::as_str) {
            // Paged compaction (`docs/spec.md` §12.8): GC-1's cuts in pages of `rows` candidate rows, nothing
            // written. The pages run to the end are `checkpoint_cuts`; the cuts wait for `checkpoint_write`.
            keys_exactly(s, &["checkpoint_pages", "rows", "expect", "note"], &["checkpoint_pages", "rows", "expect"], &ctx);
            let rows = s["rows"].as_u64().expect("rows") as usize;
            let (mut after, mut pages, mut cuts, mut absent) = (None, Vec::new(), Vec::new(), 0);
            loop {
                let page = run.rep(who).checkpoint_cuts_page(after.as_ref(), rows);
                pages.push(json!([page.rows, page.cuts.len(), page.absent]));
                cuts.extend(page.cuts);
                absent += page.absent;
                match page.next {
                    Some(k) => after = Some(k),
                    None => break,
                }
            }
            cuts.sort();
            assert_eq!((cuts.clone(), absent), run.rep(who).checkpoint_cuts(), "{ctx}: the pages are the whole answer");
            let got = json!({ "pages": pages, "cuts": cuts.iter().map(Cut::to_json).collect::<Vec<_>>(), "absent": absent });
            if let Some(m) = mismatch(&run.subst(&s["expect"]), &got, "checkpoint_pages") {
                panic!("{ctx}: {m}");
            }
            run.reps.get_mut(who).unwrap().pending = cuts;
        } else if let Some(who) = s.get("checkpoint_write").and_then(Value::as_str) {
            // One chunk of the cuts found by `checkpoint_pages`: the next `cuts` of them, in their order, as one
            // checkpoint (rules 3, one clock value).
            keys_exactly(s, &["checkpoint_write", "cuts", "note"], &["checkpoint_write", "cuts"], &ctx);
            let k = s["cuts"].as_u64().expect("cuts") as usize;
            let rest = &mut run.reps.get_mut(who).unwrap().pending;
            assert!(k >= 1 && k <= rest.len(), "{ctx}: {k} cuts asked, {} pending", rest.len());
            let cuts: Vec<Cut> = rest.drain(..k).collect();
            let pt = run.next_pt(who);
            let env = run.rep(who).author_body(Body { rules: 3, ops: vec![Op::Checkpoint { cuts }] }, pt).expect("clock");
            run.record(who, &env);
        } else if let Some(who) = s.get("prune_pages").and_then(Value::as_str) {
            // Paged compaction: the prunable bodies (no relay, no age limit) in pages of `bodies` in log-key order,
            // each page pruned before the next is asked; `expect` = the sizes of the pages. Together they are what
            // `prune` would drop.
            keys_exactly(s, &["prune_pages", "bodies", "expect", "note"], &["prune_pages", "bodies", "expect"], &ctx);
            let limit = s["bodies"].as_u64().expect("bodies") as usize;
            let whole: BTreeSet<_> = run.rep(who).prunable(None, u64::MAX, 0).into_iter().collect();
            let (mut after, mut sizes, mut pruned) = (None, Vec::new(), BTreeSet::new());
            loop {
                let page = run.rep(who).prunable_page(None, u64::MAX, 0, after.as_ref(), limit);
                let n = run.rep(who).prune_held(&page.cids);
                assert_eq!(n, page.cids.len(), "{ctx}: every body of the page goes");
                sizes.push(n);
                pruned.extend(page.cids);
                match page.next {
                    Some(k) => after = Some(k),
                    None => break,
                }
            }
            assert_eq!(pruned, whole, "{ctx}: the pages are what `prune` drops");
            assert_eq!(json!(sizes), s["expect"], "{ctx}: the pages of bodies pruned on {who}");
        } else if let Some(who) = s.get("ack").and_then(Value::as_str) {
            // §12.8 with no interval: an empty change when due (one clock value), none otherwise.
            keys_exactly(s, &["ack", "expect", "note"], &["ack", "expect"], &ctx);
            let due = run.rep(who).needs_ack(u64::MAX, 0);
            assert_eq!(json!(due), s["expect"], "{ctx}: ack due on {who}");
            if due {
                let pt = run.next_pt(who);
                // An ack as rules 2, so the vectors' cids do not depend on the engine's rules version.
                let env = run.rep(who).author_body(Body { rules: 2, ops: Vec::new() }, pt).expect("clock");
                run.record(who, &env);
            }
        } else if let Some(who) = s.get("prune").and_then(Value::as_str) {
            // §12.8 with no relay and no age limit: every stable delivered body goes.
            keys_exactly(s, &["prune", "expect", "note"], &["prune", "expect"], &ctx);
            let cids = run.rep(who).prunable(None, u64::MAX, 0);
            let n = run.rep(who).prune_held(&cids);
            assert_eq!(json!(n), s["expect"], "{ctx}: bodies pruned on {who}");
        } else if let Some(who) = s.get("check").and_then(Value::as_str) {
            keys_exactly(s, &["check", "local_day", "projection", "status", "forked", "delivered", "versions", "held", "note"], &["check"], &ctx);
            if let Some(v) = s.get("versions") {
                for (k, want) in v.as_object().unwrap() {
                    let parts: Vec<&str> = k.split(':').collect();
                    let key = (stow_todo::register::EntityType::parse(parts[0]).expect("entity type"), parts[1].to_string());
                    let got = run.rep(who).state().rows.get(&key).and_then(|r| r.text.get(parts[2])).map_or(0, |vs| vs.len());
                    assert_eq!(json!(got), *want, "{ctx}: stored versions of {k} on {who}");
                }
            }
            if let Some(h) = s.get("held") {
                assert_eq!(json!(run.rep(who).held().len()), *h, "{ctx}: held bodies on {who}");
            }
            let day = s.get("local_day").and_then(Value::as_str);
            if let Some(p) = s.get("projection") {
                run.check_projection(who, day, p, &ctx);
            }
            if let Some(st) = s.get("status") {
                for (c, want) in st.as_object().unwrap() {
                    let env = run.pool.get(c).unwrap_or_else(|| panic!("{ctx}: unknown change {c}")).clone();
                    let got = status_name(run.rep(who).status(&env.cid));
                    assert_eq!(got, want.as_str().unwrap(), "{ctx}: status of {c} on {who}");
                }
            }
            if let Some(f) = s.get("forked") {
                let r = run.rep(who);
                let got: Vec<String> = r.index().forked_devices().iter().map(|d| d.to_string()).collect();
                assert_eq!(json!(got), *f, "{ctx}: forked devices on {who}");
            }
            if let Some(d) = s.get("delivered") {
                assert_eq!(json!(run.rep(who).index().len()), *d, "{ctx}: delivered count on {who}");
            }
        } else {
            panic!("{ctx}: unknown step {step}");
        }
    }
    for (n, rep) in &run.reps {
        assert_eq!(rep.used_clock, rep.clock.len(), "{name}: replica {n}: clock values left over");
        assert_eq!(rep.used_ids, rep.ids.len(), "{name}: replica {n}: ids left over");
    }
    let fin = o["final"].as_object().unwrap();
    keys_exactly(fin, &["converged", "projection", "state", "local_day"], &["converged"], &format!("{name}: final"));
    let day = fin.get("local_day").and_then(Value::as_str);
    let names: Vec<String> = run.reps.iter().filter(|(_, r)| r.r.is_some()).map(|(n, _)| n.clone()).collect();
    if fin["converged"] == json!(true) {
        let s0 = run.rep(&names[0]).canonical_state();
        let p0 = canonical_json(&run.rep(&names[0]).projection(day).to_json());
        for n in &names[1..] {
            assert_eq!(run.rep(n).canonical_state(), s0, "{name}: final state of {n} differs from {}", names[0]);
            assert_eq!(canonical_json(&run.rep(n).projection(day).to_json()), p0, "{name}: final projection of {n}");
        }
        if let Some(p) = fin.get("projection") {
            let first = names[0].clone();
            run.check_projection(&first, day, p, &format!("{name}: final"));
        }
        let state: Value = serde_json::from_str(&s0).unwrap();
        if std::env::var("STOW_SYNC_REGEN").is_ok_and(|x| x == "1" || x == name) {
            v["final"]["state"] = state;
            std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap() + "\n").unwrap();
        } else {
            let want = fin.get("state").unwrap_or_else(|| panic!("{name}: final.state missing"));
            assert_eq!(canonical_json(want), s0, "{name}: final state differs from the vector");
        }
    } else {
        assert!(fin.get("state").is_none(), "{name}: a non-converged vector has no single final state");
        if let Some(p) = fin.get("projection") {
            for (n, e) in p.as_object().unwrap() {
                run.check_projection(n, day, e, &format!("{name}: final {n}"));
            }
        }
    }
    steps
}

#[test]
fn merge_vectors() {
    check_manifest("sync", &SYNC);
    let (mut n, mut steps) = (0, 0);
    for name in SYNC {
        steps += run_vector(name);
        n += 1;
    }
    println!("merge vectors: {n}, {steps} steps");
}
