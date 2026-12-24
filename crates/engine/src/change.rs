//! Changes (`docs/spec.md` §4.3, §6): the transport-visible envelope, the `json-v1` body and its
//! ops, the content id `cid`, and the shape checks every replica (and the relay) applies.
//!
//! Byte-level contract (other stacks must reproduce it exactly, the vectors pin it):
//! - `cid` = lowercase hex of the first 16 bytes of SHA-256 over the canonical JSON (`register::canonical_json`:
//!   keys sorted at every level, no whitespace, `serde_json` string escaping) of
//!   `{v, device, dseq, prev, deps, hlc, enc, body}`, with `body` the base64 string (SY32).
//! - A body written by this engine is the canonical JSON of `{rules, ops}`, UTF-8, then standard base64 with
//!   padding (RFC 4648 §4). A receiver hashes the base64 it was given; it never re-encodes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::frac::is_valid_key;
use super::hlc::{DeviceId, Stamp};
use super::register::{PositionKey, RelationKey, TextOp, canonical_json};
use super::schema::{Kind, Schema, Slot};

/// The envelope version this engine delivers (§16 item 3). Other versions are held and forwarded only.
pub const ENVELOPE_V: u64 = 1;
/// The body encoding (§6.1).
pub const ENC_JSON_V1: &str = "json-v1";

/// A body encoding layered over `json-v1` (§6.1), supplied by the application: the engine gives it the `json-v1`
/// bytes and gets the bytes that travel. An encrypting codec keeps a body from every transport and relay; the
/// engine holds no cipher and no key. `clear` is the canonical JSON of the envelope's other hashed fields
/// (`Envelope::clear_bytes`), which a transport can read but must not be able to move a body between: a codec
/// should bind it (an AEAD's associated data).
pub trait BodyCodec: fmt::Debug + Send + Sync {
    /// The `enc` of the changes this codec writes: 1-32 printable ASCII characters, not `json-v1`.
    fn enc(&self) -> &str;
    /// The body bytes of a new change, from its `json-v1` bytes. At most `MAX_BODY_BYTES` for a change every
    /// receiver takes: the caller leaves room for what the codec adds.
    fn encode(&self, clear: &[u8], json: &[u8]) -> Vec<u8>;
    /// The `json-v1` bytes of a received body with that `enc`. `None`: not this codec's, or it cannot be opened
    /// (another key, altered bytes); the change is then held and forwarded, not delivered.
    fn decode(&self, enc: &str, clear: &[u8], body: &[u8]) -> Option<Vec<u8>>;
}
/// Limits of §14 that a replica can check on its own.
pub const MAX_BODY_BYTES: usize = 1 << 20;
pub const MAX_DEPS: usize = 64;

/// A change's content id: the first 16 bytes of SHA-256 (SY32). Also the dot of every write in the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Cid(pub [u8; 16]);

impl Cid {
    /// Exactly 32 lowercase hex digits.
    pub fn parse(s: &str) -> Option<Cid> {
        let b = s.as_bytes();
        if b.len() != 32 || !b.iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c)) {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, chunk) in b.chunks(2).enumerate() {
            out[i] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
        }
        Some(Cid(out))
    }

    /// The first 16 bytes of SHA-256 of `bytes`.
    pub fn of(bytes: &[u8]) -> Cid {
        let d = Sha256::digest(bytes);
        let mut out = [0u8; 16];
        out.copy_from_slice(&d[..16]);
        Cid(out)
    }
}

impl fmt::Display for Cid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

/// One `deps` entry: a chain tip of the author's delivered set (SY35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Dep {
    pub device: DeviceId,
    pub dseq: u64,
    pub cid: Cid,
}

impl Dep {
    pub fn to_json(&self) -> Value {
        json!([self.device.to_string(), self.dseq, self.cid.to_string()])
    }
}

/// Why a change cannot be stored or delivered. The first three are what a relay answers per change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeError {
    BadEnvelope(String),
    CidMismatch,
    TooLarge,
    /// The body does not decode under rules this engine supports (a malformed change; never delivered).
    BadBody(String),
}

impl ChangeError {
    pub fn code(&self) -> &'static str {
        match self {
            ChangeError::BadEnvelope(_) => "BAD_ENVELOPE",
            ChangeError::CidMismatch => "CID_MISMATCH",
            ChangeError::TooLarge => "TOO_LARGE",
            ChangeError::BadBody(_) => "BAD_BODY",
        }
    }
}

fn bad(msg: impl Into<String>) -> ChangeError {
    ChangeError::BadEnvelope(msg.into())
}

/// The transport-visible envelope (§6.1). `body` is the base64 text exactly as received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub v: u64,
    pub cid: Cid,
    pub device: DeviceId,
    pub dseq: u64,
    pub prev: Option<Cid>,
    pub deps: Vec<Dep>,
    pub hlc: Stamp,
    pub enc: String,
    pub body: String,
}

impl Envelope {
    /// The object the `cid` is computed over: every field but `cid`.
    fn hashed_json(&self) -> Value {
        json!({
            "v": self.v,
            "device": self.device.to_string(),
            "dseq": self.dseq,
            "prev": self.prev.map(|c| c.to_string()),
            "deps": self.deps.iter().map(Dep::to_json).collect::<Vec<_>>(),
            "hlc": self.hlc.to_string(),
            "enc": self.enc,
            "body": self.body,
        })
    }

    /// What a `BodyCodec` binds a body to: the canonical JSON of the hashed fields without `body`.
    pub fn clear_bytes(&self) -> Vec<u8> {
        let mut v = self.hashed_json();
        v.as_object_mut().expect("an object").remove("body");
        canonical_json(&v).into_bytes()
    }

    /// SY32: the content id these fields hash to.
    pub fn compute_cid(&self) -> Cid {
        Cid::of(canonical_json(&self.hashed_json()).as_bytes())
    }

    pub fn to_json(&self) -> Value {
        let mut v = self.hashed_json();
        v["cid"] = Value::String(self.cid.to_string());
        v
    }

    /// One line of a JSONL segment or a pull page.
    pub fn to_line(&self) -> String {
        canonical_json(&self.to_json())
    }

    /// Shape check (SY33): exactly the nine keys with their types, sorted unique `deps` naming no
    /// reserved device, `prev` null exactly for `dseq` 1, `enc` 1-32 printable ASCII, at most 64 deps, a body of
    /// at most 1 MiB decoded, and a `cid` equal to the recomputed one. A change that fails is not a valid
    /// element of any set, so refusing it is the same decision on every replica.
    pub fn from_json(v: &Value) -> Result<Envelope, ChangeError> {
        Envelope::from_json_sized(v, MAX_BODY_BYTES)
    }

    /// A change read back from the device's own storage: the same check without the body limit. The limit is a
    /// rule of receiving (SY33); a replica can hold a change of its own above it (sealed before SY81, or SY88's
    /// op from an earlier build or a migrated file), which stays on its device and must still be read.
    pub fn from_stored_json(v: &Value) -> Result<Envelope, ChangeError> {
        Envelope::from_json_sized(v, usize::MAX)
    }

    fn from_json_sized(v: &Value, body_max: usize) -> Result<Envelope, ChangeError> {
        let o = v.as_object().ok_or_else(|| bad("not an object"))?;
        const KEYS: [&str; 9] = ["v", "cid", "device", "dseq", "prev", "deps", "hlc", "enc", "body"];
        if o.len() != KEYS.len() || !KEYS.iter().all(|k| o.contains_key(*k)) {
            return Err(bad("keys must be exactly v, cid, device, dseq, prev, deps, hlc, enc, body"));
        }
        let ver = o["v"].as_u64().filter(|x| *x >= 1).ok_or_else(|| bad("v"))?;
        let cid = o["cid"].as_str().and_then(Cid::parse).ok_or_else(|| bad("cid"))?;
        let device = o["device"].as_str().and_then(DeviceId::parse).filter(|d| !d.is_derived()).ok_or_else(|| bad("device"))?;
        let dseq = o["dseq"].as_u64().filter(|x| *x >= 1).ok_or_else(|| bad("dseq"))?;
        let prev = match &o["prev"] {
            Value::Null => None,
            p => Some(p.as_str().and_then(Cid::parse).ok_or_else(|| bad("prev"))?),
        };
        if prev.is_none() != (dseq == 1) {
            return Err(bad("prev must be null exactly for dseq 1"));
        }
        let raw_deps = o["deps"].as_array().ok_or_else(|| bad("deps"))?;
        if raw_deps.len() > MAX_DEPS {
            return Err(bad("more than 64 deps"));
        }
        let mut deps = Vec::with_capacity(raw_deps.len());
        for d in raw_deps {
            let a = d.as_array().filter(|a| a.len() == 3).ok_or_else(|| bad("deps entry"))?;
            let dev = a[0].as_str().and_then(DeviceId::parse).filter(|d| !d.is_derived()).ok_or_else(|| bad("deps device"))?;
            let n = a[1].as_u64().filter(|x| *x >= 1).ok_or_else(|| bad("deps dseq"))?;
            let c = a[2].as_str().and_then(Cid::parse).ok_or_else(|| bad("deps cid"))?;
            deps.push(Dep { device: dev, dseq: n, cid: c });
        }
        if deps.windows(2).any(|w| w[0] >= w[1]) {
            return Err(bad("deps must be sorted and unique"));
        }
        let hlc = o["hlc"].as_str().and_then(Stamp::parse).ok_or_else(|| bad("hlc"))?;
        let enc = o["enc"].as_str().ok_or_else(|| bad("enc"))?.to_string();
        if enc.is_empty() || enc.len() > 32 || !enc.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            return Err(bad("enc must be 1-32 printable ASCII characters"));
        }
        let body = o["body"].as_str().ok_or_else(|| bad("body"))?.to_string();
        let decoded = base64_decode(&body).ok_or_else(|| bad("body is not base64"))?;
        if decoded.len() > body_max {
            return Err(ChangeError::TooLarge);
        }
        let env = Envelope { v: ver, cid, device, dseq, prev, deps, hlc, enc, body };
        if env.compute_cid() != env.cid {
            return Err(ChangeError::CidMismatch);
        }
        Ok(env)
    }

    pub fn from_line(line: &str) -> Result<Envelope, ChangeError> {
        let v: Value = serde_json::from_str(line).map_err(|e| bad(format!("not JSON: {e}")))?;
        Envelope::from_json(&v)
    }

    /// Decodes the body if this engine can deliver it: envelope `v` 1, `enc: json-v1`, rules up to `RULES`. `Ok(None)` =
    /// held and forwarded but not delivered (a newer `v`, encoding or rules version, SY80); `Err` = malformed
    /// under rules this engine supports (held as corrupt, never delivered).
    pub fn decode_body<S: Schema>(&self) -> Result<Option<Body<S>>, ChangeError> {
        self.decode_body_with(None)
    }

    /// `decode_body` with the application's codec for the encodings it knows. A body the codec cannot open is
    /// `Ok(None)`, like any encoding this engine does not know; what it opens is then read as `json-v1`.
    pub fn decode_body_with<S: Schema>(&self, codec: Option<&dyn BodyCodec>) -> Result<Option<Body<S>>, ChangeError> {
        if self.v != ENVELOPE_V {
            return Ok(None);
        }
        let bytes = base64_decode(&self.body).ok_or_else(|| ChangeError::BadBody("not base64".into()))?;
        let bytes = if self.enc == ENC_JSON_V1 {
            bytes
        } else {
            match codec.and_then(|c| c.decode(&self.enc, &self.clear_bytes(), &bytes)) {
                Some(json) => json,
                None => return Ok(None),
            }
        };
        let v: Value = serde_json::from_slice(&bytes).map_err(|e| ChangeError::BadBody(format!("not JSON: {e}")))?;
        let rules = v.get("rules").and_then(Value::as_u64).ok_or_else(|| ChangeError::BadBody("rules".into()))?;
        if rules > S::RULES {
            return Ok(None);
        }
        Body::from_json(&v).map(Some)
    }

    pub fn header(&self) -> Header {
        Header { cid: self.cid, device: self.device, dseq: self.dseq, prev: self.prev, deps: self.deps.clone(), hlc: self.hlc }
    }

    /// Builds and seals an envelope for `body` (the author side): canonical body JSON, base64, cid.
    pub fn seal<S: Schema>(device: DeviceId, dseq: u64, prev: Option<Cid>, deps: Vec<Dep>, hlc: Stamp, body: &Body<S>) -> Envelope {
        Envelope::seal_with(None, device, dseq, prev, deps, hlc, body)
    }

    /// `seal` through the application's codec: `enc` is the codec's and the body is what it made of the canonical
    /// body JSON. The `cid` covers those bytes, so no rule changes.
    pub fn seal_with<S: Schema>(codec: Option<&dyn BodyCodec>, device: DeviceId, dseq: u64, prev: Option<Cid>, mut deps: Vec<Dep>, hlc: Stamp, body: &Body<S>) -> Envelope {
        deps.sort();
        deps.dedup();
        let json = canonical_json(&body.to_json());
        let enc = codec.map_or(ENC_JSON_V1, |c| c.enc()).to_string();
        let mut env = Envelope { v: ENVELOPE_V, cid: Cid([0; 16]), device, dseq, prev, deps, hlc, enc, body: String::new() };
        env.body = match codec {
            Some(c) => base64_encode(&c.encode(&env.clear_bytes(), json.as_bytes())),
            None => base64_encode(json.as_bytes()),
        };
        env.cid = env.compute_cid();
        env
    }
}

/// The causal part of a change (everything but the body): what the causal index keeps for every delivered
/// change, and what a snapshot carries for the changes it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub cid: Cid,
    pub device: DeviceId,
    pub dseq: u64,
    pub prev: Option<Cid>,
    pub deps: Vec<Dep>,
    pub hlc: Stamp,
}

impl Header {
    pub fn to_json(&self) -> Value {
        json!([
            self.cid.to_string(),
            self.device.to_string(),
            self.dseq,
            self.prev.map(|c| c.to_string()),
            self.deps.iter().map(Dep::to_json).collect::<Vec<_>>(),
            self.hlc.to_string()
        ])
    }

    pub fn from_json(v: &Value) -> Option<Header> {
        let a = v.as_array().filter(|a| a.len() == 6)?;
        let prev = match &a[3] {
            Value::Null => None,
            p => Some(Cid::parse(p.as_str()?)?),
        };
        let mut deps = Vec::new();
        for d in a[4].as_array()? {
            let e = d.as_array().filter(|e| e.len() == 3)?;
            deps.push(Dep { device: DeviceId::parse(e[0].as_str()?)?, dseq: e[1].as_u64()?, cid: Cid::parse(e[2].as_str()?)? });
        }
        Some(Header {
            cid: Cid::parse(a[0].as_str()?)?,
            device: DeviceId::parse(a[1].as_str()?)?,
            dseq: a[2].as_u64()?,
            prev,
            deps,
            hlc: Stamp::parse(a[5].as_str()?)?,
        })
    }
}

/// One value in a `set` op: a text write for `title` / `notes` registers, a plain value otherwise.
#[derive(Debug, Clone, PartialEq)]
pub enum SetValue {
    Text(TextOp),
    Plain(Value),
}

/// One op of a body (§6.2). Every op takes the change's stamp and dot (SY47).
#[derive(Debug, Clone, PartialEq)]
pub enum Op<S: Schema> {
    /// Creation or update of registers of one row. Register names not in the catalogue are kept as `lww`
    /// (SY48).
    Set { t: S::Entity, id: String, v: BTreeMap<String, SetValue> },
    /// A tag relation: `{position}` attached, null detached.
    Rel { key: RelationKey<S>, v: Value },
    /// A position: a fractional key, or null.
    Pos { key: PositionKey<S>, v: Option<String> },
    Purge { t: S::Entity, id: String, successor: Option<(S::Entity, String)> },
    Clear { task: String, mark: Stamp },
    Hello,
    Retire { device: DeviceId },
    /// GC-1 (rules 3): per text register, the cut its author found; versions of that register in the checkpoint's
    /// causal past with a smaller stamp are absent (GC-2). Empty under rules 1 and 2 (no effect).
    Checkpoint { cuts: Vec<Cut<S>> },
}

/// The parts of the state the ops of a change write (`Op::keys`): all that `State::apply` reads or changes for
/// them, besides the membership sets and the checkpoint list, which are not keyed by an entity. A store that keeps
/// the state elsewhere loads these, applies the change to them alone, and writes them back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys<S: Schema> {
    /// Rows a `set` writes.
    pub rows: BTreeSet<(S::Entity, String)>,
    pub relations: BTreeSet<RelationKey<S>>,
    pub positions: BTreeSet<PositionKey<S>>,
    /// Entities a `purge` adds a tombstone to (its successor is part of the tombstone, not a key of its own).
    pub tombstones: BTreeSet<(S::Entity, String)>,
    /// Tasks a `clear` adds a cleared mark to.
    pub cleared_tasks: BTreeSet<String>,
    /// Text registers a checkpoint cuts: `State::collapse` for that checkpoint removes versions of these, and of
    /// nothing else (so their rows are needed too, though `apply` itself only records the cuts).
    pub registers_cut: BTreeSet<(S::Entity, String, S::Text)>,
}

impl<S: Schema> Default for Keys<S> {
    fn default() -> Self {
        Keys { rows: BTreeSet::new(), relations: BTreeSet::new(), positions: BTreeSet::new(), tombstones: BTreeSet::new(), cleared_tasks: BTreeSet::new(), registers_cut: BTreeSet::new() }
    }
}

impl<S: Schema> Keys<S> {
    pub fn of(ops: &[Op<S>]) -> Keys<S> {
        let mut out = Keys::default();
        for op in ops {
            op.keys(&mut out);
        }
        out
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
            && self.relations.is_empty()
            && self.positions.is_empty()
            && self.tombstones.is_empty()
            && self.cleared_tasks.is_empty()
            && self.registers_cut.is_empty()
    }
}

/// One cut of a checkpoint (GC-1): the text register `(t, id, field)` and the cut version's stamp. Every version of
/// that register in the checkpoint's causal past is an ancestor-or-self or a descendant-or-self of the cut, so "in
/// the past and stamp below the cut's" is exactly "a strict ancestor of the cut" (stamps grow along causality).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cut<S: Schema> {
    pub t: S::Entity,
    pub id: String,
    pub field: S::Text,
    pub stamp: Stamp,
}

impl<S: Schema> Cut<S> {
    pub fn to_json(&self) -> Value {
        json!([self.t.as_str(), self.id, self.field.as_str(), self.stamp.to_string()])
    }

    pub fn from_json(v: &Value) -> Option<Cut<S>> {
        let a = v.as_array().filter(|a| a.len() == 4)?;
        let t = <S::Entity>::parse(a[0].as_str()?)?;
        let id = a[1].as_str().filter(|s| !s.is_empty())?.to_string();
        let field = <S::Text>::parse(a[2].as_str()?)?;
        if !S::cut_allowed(t, field) {
            return None;
        }
        Some(Cut { t, id, field, stamp: Stamp::parse(a[3].as_str()?)? })
    }
}

fn body_err(msg: impl Into<String>) -> ChangeError {
    ChangeError::BadBody(msg.into())
}

fn str_field<'a>(o: &'a Map<String, Value>, k: &str) -> Result<&'a str, ChangeError> {
    o.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| body_err(format!("{k}")))
}

fn exact_keys(o: &Map<String, Value>, keys: &[&str]) -> Result<(), ChangeError> {
    if o.len() != keys.len() || !keys.iter().all(|k| o.contains_key(*k)) {
        return Err(body_err(format!("op keys must be exactly {keys:?}")));
    }
    Ok(())
}

impl<S: Schema> Op<S> {
    /// Adds to `out` the parts of the state this op writes when its change is delivered (`Keys`).
    pub fn keys(&self, out: &mut Keys<S>) {
        match self {
            // An empty `set` writes nothing and creates no row.
            Op::Set { v, .. } if v.is_empty() => {}
            Op::Set { t, id, .. } => {
                out.rows.insert((*t, id.clone()));
            }
            Op::Rel { key, .. } => {
                out.relations.insert(key.clone());
            }
            Op::Pos { key, .. } => {
                out.positions.insert(key.clone());
            }
            Op::Purge { t, id, .. } => {
                out.tombstones.insert((*t, id.clone()));
            }
            Op::Clear { task, .. } => {
                out.cleared_tasks.insert(task.clone());
            }
            Op::Hello | Op::Retire { .. } => {}
            Op::Checkpoint { cuts } => {
                out.registers_cut.extend(cuts.iter().map(|c| (c.t, c.id.clone(), c.field)));
            }
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Op::Set { t, id, v } => {
                let mut m = Map::new();
                for (k, x) in v {
                    m.insert(
                        k.clone(),
                        match x {
                            SetValue::Text(op) => op.to_json(),
                            SetValue::Plain(p) => p.clone(),
                        },
                    );
                }
                json!({ "op": "set", "t": t.as_str(), "id": id, "v": Value::Object(m) })
            }
            Op::Rel { key, v } => json!({ "op": "rel", "r": key.relation.as_str(), "owner": key.owner, "tag": key.tag, "v": v }),
            Op::Pos { key, v } => {
                json!({ "op": "pos", "list": key.list_id, "et": key.entity_type.as_str(), "eid": key.entity_id, "v": v })
            }
            Op::Purge { t, id, successor } => json!({
                "op": "purge", "t": t.as_str(), "id": id,
                "successor": successor.as_ref().map(|(st, sid)| json!({ "t": st.as_str(), "id": sid })),
            }),
            Op::Clear { task, mark } => json!({ "op": "clear", "task": task, "mark": mark.to_string() }),
            Op::Hello => json!({ "op": "hello" }),
            Op::Retire { device } => json!({ "op": "retire", "device": device.to_string() }),
            Op::Checkpoint { cuts } if cuts.is_empty() => json!({ "op": "checkpoint" }),
            Op::Checkpoint { cuts } => json!({ "op": "checkpoint", "cuts": cuts.iter().map(Cut::to_json).collect::<Vec<_>>() }),
        }
    }

    /// Strict decoding of one op (rules 1 and 2 share the op set). Unknown op kinds, entity types or relation names, a text
    /// register written with a plain value (or the reverse), a write to the derived `conflicts` register, and
    /// an invalid fractional key are all malformed.
    pub fn from_json(v: &Value) -> Result<Op<S>, ChangeError> {
        let o = v.as_object().ok_or_else(|| body_err("op is not an object"))?;
        let kind = o.get("op").and_then(Value::as_str).ok_or_else(|| body_err("op"))?;
        let entity = |k: &str| -> Result<S::Entity, ChangeError> {
            <S::Entity>::parse(o.get(k).and_then(Value::as_str).unwrap_or("")).ok_or_else(|| body_err(format!("{k}: unknown entity type")))
        };
        match kind {
            "set" => {
                exact_keys(o, &["op", "t", "id", "v"])?;
                let t = entity("t")?;
                let id = str_field(o, "id")?.to_string();
                let regs = o["v"].as_object().ok_or_else(|| body_err("set v"))?;
                let mut out = BTreeMap::new();
                for (name, x) in regs {
                    let value = match S::slot(t, name) {
                        Some(Slot::Derived) => return Err(body_err(format!("{name} is derived and cannot be written"))),
                        Some(Slot::Text) => SetValue::Text(TextOp::from_json(x).ok_or_else(|| body_err(format!("{name}: text op")))?),
                        _ => SetValue::Plain(x.clone()),
                    };
                    out.insert(name.clone(), value);
                }
                Ok(Op::Set { t, id, v: out })
            }
            "rel" => {
                exact_keys(o, &["op", "r", "owner", "tag", "v"])?;
                let relation = <S::Relation>::parse(o["r"].as_str().unwrap_or("")).ok_or_else(|| body_err("rel r"))?;
                let key = RelationKey { relation, owner: str_field(o, "owner")?.into(), tag: str_field(o, "tag")?.into() };
                let val = &o["v"];
                if !(val.is_null() || val.is_object()) {
                    return Err(body_err("rel v must be an object or null"));
                }
                Ok(Op::Rel { key, v: val.clone() })
            }
            "pos" => {
                exact_keys(o, &["op", "list", "et", "eid", "v"])?;
                let key = PositionKey { list_id: str_field(o, "list")?.into(), entity_type: entity("et")?, entity_id: str_field(o, "eid")?.into() };
                let val = match &o["v"] {
                    Value::Null => None,
                    Value::String(s) if is_valid_key(s) => Some(s.clone()),
                    _ => return Err(body_err("pos v must be a valid fractional key or null")),
                };
                Ok(Op::Pos { key, v: val })
            }
            "purge" => {
                exact_keys(o, &["op", "t", "id", "successor"])?;
                let successor = match &o["successor"] {
                    Value::Null => None,
                    Value::Object(s) => {
                        exact_keys(s, &["t", "id"])?;
                        let st = <S::Entity>::parse(s["t"].as_str().unwrap_or("")).ok_or_else(|| body_err("successor t"))?;
                        Some((st, str_field(s, "id")?.to_string()))
                    }
                    _ => return Err(body_err("successor")),
                };
                Ok(Op::Purge { t: entity("t")?, id: str_field(o, "id")?.into(), successor })
            }
            "clear" => {
                exact_keys(o, &["op", "task", "mark"])?;
                let mark = o["mark"].as_str().and_then(Stamp::parse).ok_or_else(|| body_err("clear mark"))?;
                Ok(Op::Clear { task: str_field(o, "task")?.into(), mark })
            }
            "hello" => exact_keys(o, &["op"]).map(|_| Op::Hello),
            "retire" => {
                exact_keys(o, &["op", "device"])?;
                let device = o["device"].as_str().and_then(DeviceId::parse).filter(|d| !d.is_derived()).ok_or_else(|| body_err("retire device"))?;
                Ok(Op::Retire { device })
            }
            "checkpoint" if o.contains_key("cuts") => {
                exact_keys(o, &["op", "cuts"])?;
                let cuts = o["cuts"].as_array().ok_or_else(|| body_err("cuts"))?.iter().map(Cut::from_json).collect::<Option<Vec<_>>>();
                let cuts = cuts.filter(|c| !c.is_empty() && c.windows(2).all(|w| w[0] < w[1])).ok_or_else(|| body_err("cuts must be valid, sorted and unique"))?;
                Ok(Op::Checkpoint { cuts })
            }
            "checkpoint" => exact_keys(o, &["op"]).map(|_| Op::Checkpoint { cuts: Vec::new() }),
            other => Err(body_err(format!("unknown op {other:?}"))),
        }
    }
}

/// A `json-v1` body.
#[derive(Debug, Clone, PartialEq)]
pub struct Body<S: Schema> {
    pub rules: u64,
    pub ops: Vec<Op<S>>,
}

impl<S: Schema> Body<S> {
    /// A body under this engine's rules version (SY80). Rules 3 bodies were written only for checkpoints with cuts;
    /// rules 4 changes the projection of any set, so every body names it.
    pub fn new(ops: Vec<Op<S>>) -> Body<S> {
        Body { rules: S::RULES, ops }
    }

    pub fn to_json(&self) -> Value {
        json!({ "rules": self.rules, "ops": self.ops.iter().map(Op::to_json).collect::<Vec<_>>() })
    }

    pub fn from_json(v: &Value) -> Result<Body<S>, ChangeError> {
        let o = v.as_object().ok_or_else(|| body_err("body is not an object"))?;
        exact_keys(o, &["rules", "ops"])?;
        let rules = o["rules"].as_u64().filter(|r| *r >= 1).ok_or_else(|| body_err("rules"))?;
        let ops = o["ops"].as_array().ok_or_else(|| body_err("ops"))?.iter().map(Op::from_json).collect::<Result<Vec<_>, _>>()?;
        Ok(Body { rules, ops })
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/// `B64` inverted: the 6-bit value of each alphabet byte, `NOT_B64` for every other byte (one lookup per character).
const NOT_B64: u8 = 0xff;
const B64_DEC: [u8; 256] = {
    let mut t = [NOT_B64; 256];
    let mut i = 0;
    while i < 64 {
        t[B64[i] as usize] = i as u8;
        i += 1;
    }
    t
};

/// Standard base64 with padding (RFC 4648 §4).
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Strict decoding: length a multiple of 4, padding only at the end, and the unused bits of the last group
/// zero, so every byte string has exactly one accepted encoding.
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 4 != 0 {
        return None;
    }
    let val = |c: u8| match B64_DEC[c as usize] {
        NOT_B64 => None,
        x => Some(u32::from(x)),
    };
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    for (i, q) in b.chunks(4).enumerate() {
        let last = i == b.len() / 4 - 1;
        let pad = q.iter().rev().take_while(|c| **c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for (j, c) in q.iter().enumerate() {
            let x = if j >= 4 - pad { 0 } else { val(*c)? };
            n = (n << 6) | x;
        }
        if (pad == 1 && n & 0xff != 0) || (pad == 2 && n & 0xffff != 0) {
            return None;
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{Body, Demo, EntityType, Flip, Op, RULES, TextField};

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        // RFC 4648 §10.
        for (raw, enc) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64_encode(raw.as_bytes()), enc);
            assert_eq!(base64_decode(enc).unwrap(), raw.as_bytes());
        }
        for bad in ["Zg=", "Zh==", "Z===", "Zg==Zg==", "Zm9v!", "Zm9"] {
            assert_eq!(base64_decode(bad), None, "{bad}");
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(base64_decode(&base64_encode(&all)).unwrap(), all);
    }

    /// A decoder written apart from `base64_decode`: character ranges instead of the alphabet table, and the
    /// whole input read as one bit stream. Strict in the same three ways (length a multiple of 4, at most two
    /// `=` and only at the very end, the unused bits after the last byte zero).
    fn reference_decode(s: &[u8]) -> Option<Vec<u8>> {
        if s.len() % 4 != 0 {
            return None;
        }
        let pad = s.iter().rev().take_while(|c| **c == b'=').count();
        if pad > 2 {
            return None;
        }
        let (mut acc, mut bits, mut out) = (0u32, 0u32, Vec::new());
        for &c in &s[..s.len() - pad] {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            acc = (acc << 6) | u32::from(v);
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
                acc &= (1 << bits) - 1;
            }
        }
        // What is left must be the zero bits of a padded last group: 2 bits before "=", 4 before "==".
        if acc != 0 || bits != [0, 2, 4][pad] {
            return None;
        }
        Some(out)
    }

    fn agree(s: &[u8], accepted: &mut usize, rejected: &mut usize) {
        let text = String::from_utf8_lossy(s);
        // Bytes that are not UTF-8 never reach base64_decode (it takes a &str); their lossy text holds U+FFFD,
        // which must be refused like any other byte outside the alphabet.
        let want = if std::str::from_utf8(s).is_ok() { reference_decode(s) } else { None };
        let got = base64_decode(&text);
        assert_eq!(got, want, "{:?}", text);
        match got {
            Some(bytes) => {
                assert_eq!(base64_encode(&bytes), text, "one accepted encoding per byte string");
                *accepted += 1;
            }
            None => *rejected += 1,
        }
    }

    #[test]
    fn base64_decode_is_exactly_as_strict_as_a_reference() {
        let (mut accepted, mut rejected) = (0usize, 0usize);
        // Every byte 0 to 255 in every position of one and two groups, full and padded with "=" and "==".
        for base in ["QUJD", "QUI=", "QQ==", "QUJDQUJD", "QUJDQUI=", "QUJDQQ=="] {
            for at in 0..base.len() {
                for b in 0..=255u8 {
                    let mut s = base.as_bytes().to_vec();
                    s[at] = b;
                    agree(&s, &mut accepted, &mut rejected);
                }
            }
        }
        // Runs of one to four "=" at every position of every length up to 16.
        for len in 0..=16usize {
            for at in 0..len {
                for run in 1..=4usize.min(len - at) {
                    let mut s: Vec<u8> = (0..len).map(|i| B64[(i * 7 + 3) % 64]).collect();
                    s[at..at + run].fill(b'=');
                    agree(&s, &mut accepted, &mut rejected);
                }
            }
        }
        // Every last character of a padded group, so every pattern of the unused bits, zero and not.
        for c in B64.iter().chain(b"=-_ !\n") {
            agree(&[b'Q', *c, b'=', b'='], &mut accepted, &mut rejected);
            agree(&[b'Q', b'U', *c, b'='], &mut accepted, &mut rejected);
            agree(&[b'Q', b'U', b'J', b'D', b'Q', *c, b'=', b'='], &mut accepted, &mut rejected);
            agree(&[b'Q', b'U', b'J', b'D', b'Q', b'U', *c, b'='], &mut accepted, &mut rejected);
        }
        // Random strings over the alphabet, "=" and a few bytes outside it (a fixed seed).
        let pool: Vec<u8> = B64.iter().copied().chain(*b"====-_ \n\0").chain([0x80, 0xc3, 0xff]).collect();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let len = (x % 13) as usize;
            let s: Vec<u8> = (0..len)
                .map(|i| {
                    let r = x.rotate_left(i as u32 * 5);
                    // Mostly alphabet so that some random strings decode.
                    if r & 0xf != 0 { B64[(r >> 8) as usize % 64] } else { pool[(r >> 16) as usize % pool.len()] }
                })
                .collect();
            agree(&s, &mut accepted, &mut rejected);
        }
        assert!(accepted > 10_000 && rejected > 10_000, "accepted {accepted}, rejected {rejected}");
    }

    #[test]
    fn cid_parse_and_display() {
        let c = Cid::parse("5d41402abc4b2a76b9719d911017c592").unwrap();
        assert_eq!(c.to_string(), "5d41402abc4b2a76b9719d911017c592");
        assert_eq!(Cid::parse("5D41402ABC4B2A76B9719D911017C592"), None);
        assert_eq!(Cid::parse("5d41402abc4b2a76b9719d911017c59"), None);
        // md5("hello") is the spec example's cid; sha256("hello")[..16] is what Cid::of gives.
        assert_eq!(Cid::of(b"hello").to_string(), "2cf24dba5fb0a30e26e83b2ac5b9e29e");
    }

    #[test]
    fn a_codec_writes_its_encoding_and_only_it_reads_the_body() {
        let dev = DeviceId::parse("9f3e1a2b3c4d5e6f").unwrap();
        let stamp = Stamp::parse("01a1deb4724b-0000-9f3e1a2b3c4d5e6f").unwrap();
        let body = Body::new(vec![Op::Hello]);
        let env = Envelope::seal_with(Some(&Flip(7)), dev, 1, None, vec![], stamp, &body);
        assert_eq!(env.enc, "flip-v1+json-v1");
        assert_ne!(env.body, sample().body);
        // The shape check and the cid are those of any change: a relay stores it without the codec.
        let back = Envelope::from_json(&env.to_json()).unwrap();
        assert_eq!(back, env);
        assert_eq!(back.decode_body_with::<Demo>(Some(&Flip(7))).unwrap(), Some(body.clone()));
        // Without the codec, or with one that cannot open it: held and forwarded, not corrupt.
        assert_eq!(back.decode_body::<Demo>().unwrap(), None);
        assert_eq!(back.decode_body_with::<Demo>(Some(&Flip(8))).unwrap(), None);
        // The body is bound to the clear fields: under another header it does not open.
        let mut moved = env.clone();
        moved.dseq = 2;
        moved.prev = Some(env.cid);
        moved.cid = moved.compute_cid();
        assert_eq!(moved.decode_body_with::<Demo>(Some(&Flip(7))).unwrap(), None);
        // What the codec opens is read as json-v1: a body that is not is corrupt.
        let mut bad = env.clone();
        bad.body = base64_encode(&Flip(7).encode(&bad.clear_bytes(), b"{"));
        bad.cid = bad.compute_cid();
        assert_eq!(bad.decode_body_with::<Demo>(Some(&Flip(7))).unwrap_err().code(), "BAD_BODY");
        // A json-v1 change is read with or without a codec.
        assert_eq!(sample().decode_body_with::<Demo>(Some(&Flip(7))).unwrap(), Some(body));
        assert!(!String::from_utf8(env.clear_bytes()).unwrap().contains("body"));
    }

    fn sample() -> Envelope {
        let dev = DeviceId::parse("9f3e1a2b3c4d5e6f").unwrap();
        let body = Body::new(vec![Op::Hello]);
        Envelope::seal(dev, 1, None, vec![], Stamp::parse("01a1deb4724b-0000-9f3e1a2b3c4d5e6f").unwrap(), &body)
    }

    #[test]
    fn envelopes_round_trip_and_check_their_cid() {
        let env = sample();
        assert_eq!(env.body, base64_encode(br#"{"ops":[{"op":"hello"}],"rules":5}"#));
        let back = Envelope::from_line(&env.to_line()).unwrap();
        assert_eq!(back, env);
        assert_eq!(back.decode_body::<Demo>().unwrap().unwrap(), Body::new(vec![Op::Hello]));
        let mut j = env.to_json();
        j["dseq"] = json!(2);
        assert_eq!(Envelope::from_json(&j).unwrap_err().code(), "BAD_ENVELOPE", "prev null needs dseq 1");
        let mut j = env.to_json();
        j["hlc"] = json!("01a1deb4724b-0001-9f3e1a2b3c4d5e6f");
        assert_eq!(Envelope::from_json(&j).unwrap_err(), ChangeError::CidMismatch);
        let mut j = env.to_json();
        j["extra"] = json!(1);
        assert_eq!(Envelope::from_json(&j).unwrap_err().code(), "BAD_ENVELOPE");
        let mut j = env.to_json();
        j["device"] = json!("0000000000000000");
        assert_eq!(Envelope::from_json(&j).unwrap_err().code(), "BAD_ENVELOPE", "the reserved id");
    }

    #[test]
    fn newer_versions_are_held_not_malformed() {
        let dev = DeviceId::parse("9f3e1a2b3c4d5e6f").unwrap();
        let stamp = Stamp::parse("01a1deb4724b-0000-9f3e1a2b3c4d5e6f").unwrap();
        let mut body = Body::new(vec![Op::Hello]);
        body.rules = 99;
        let env = Envelope::seal(dev, 1, None, vec![], stamp, &body);
        assert_eq!(env.decode_body::<Demo>().unwrap(), None, "rules 99: held, not delivered");
        // A rules-1 body (written before SP30) is still delivered.
        let mut old = Body::new(vec![Op::Hello]);
        old.rules = 1;
        assert_eq!(Envelope::seal(dev, 1, None, vec![], stamp, &old).decode_body::<Demo>().unwrap(), Some(old));
        body.rules = RULES + 1;
        assert_eq!(Envelope::seal(dev, 1, None, vec![], stamp, &body).decode_body::<Demo>().unwrap(), None, "the next rules version is held");
        // Rules 5: every body names it, a checkpoint with cuts (rules 3) included.
        assert_eq!(Body::new(vec![Op::Hello, Op::Checkpoint { cuts: vec![] }]).rules, 5);
        let cut = Cut { t: EntityType::Task, id: "t".into(), field: TextField::Notes, stamp };
        assert_eq!(Body::new(vec![Op::Checkpoint { cuts: vec![cut] }]).rules, 5);
        // A rules-4 body (written before repeats) is still delivered.
        let mut r4 = Body::new(vec![Op::Hello]);
        r4.rules = 4;
        assert_eq!(Envelope::seal(dev, 1, None, vec![], stamp, &r4).decode_body::<Demo>().unwrap(), Some(r4));
        // A rules-3 body (a checkpoint written under rules 3) is still delivered.
        let mut rules3 = Body::new(vec![Op::Hello]);
        rules3.rules = 3;
        assert_eq!(Envelope::seal(dev, 1, None, vec![], stamp, &rules3).decode_body::<Demo>().unwrap(), Some(rules3));
        let mut env2 = sample();
        env2.enc = "aead-v1+json-v1".into();
        env2.cid = env2.compute_cid();
        assert_eq!(Envelope::from_json(&env2.to_json()).unwrap().decode_body::<Demo>().unwrap(), None);
        // A malformed body under rules 1 is an error.
        let mut env3 = sample();
        env3.body = base64_encode(br#"{"rules":1,"ops":[{"op":"frobnicate"}]}"#);
        env3.cid = env3.compute_cid();
        assert_eq!(env3.decode_body::<Demo>().unwrap_err().code(), "BAD_BODY");
    }

    #[test]
    fn ops_round_trip_and_reject_malformed() {
        let ops = [
            json!({ "op": "set", "t": "task", "id": "t1", "v": { "title": { "text": "x", "base": [] }, "due_at": null, "future_reg": 3 } }),
            json!({ "op": "rel", "r": "task_tags", "owner": "t1", "tag": "g", "v": { "position": "a0" } }),
            json!({ "op": "rel", "r": "task_tags", "owner": "t1", "tag": "g", "v": null }),
            json!({ "op": "pos", "list": "inbox", "et": "task", "eid": "t1", "v": "a0V" }),
            json!({ "op": "purge", "t": "task", "id": "t1", "successor": { "t": "project", "id": "p" } }),
            json!({ "op": "purge", "t": "task", "id": "t1", "successor": null }),
            json!({ "op": "clear", "task": "t1", "mark": "01a1deb47100-0000-bbbbbbbbbbbbbbbb" }),
            json!({ "op": "hello" }),
            json!({ "op": "retire", "device": "aaaaaaaaaaaaaaaa" }),
            json!({ "op": "checkpoint" }),
            json!({ "op": "checkpoint", "cuts": [["task", "t1", "title", "01a1deb47100-0000-bbbbbbbbbbbbbbbb"], ["project", "p", "notes", "01a1deb47100-0000-bbbbbbbbbbbbbbbb"]] }),
        ];
        for o in ops {
            let op = Op::from_json(&o).unwrap();
            assert_eq!(canonical_json(&op.to_json()), canonical_json(&o));
        }
        for bad in [
            json!({ "op": "set", "t": "task", "id": "t1", "v": { "title": "plain" } }),
            json!({ "op": "set", "t": "task", "id": "t1", "v": { "conflicts": [] } }),
            json!({ "op": "set", "t": "widget", "id": "t1", "v": {} }),
            json!({ "op": "set", "t": "task", "id": "", "v": {} }),
            json!({ "op": "pos", "list": "inbox", "et": "task", "eid": "t1", "v": "a0V0" }),
            json!({ "op": "rel", "r": "task_tags", "owner": "t1", "tag": "g", "v": 3 }),
            json!({ "op": "hello", "x": 1 }),
            json!({ "op": "frobnicate" }),
            json!({ "op": "checkpoint", "cuts": [] }),
            json!({ "op": "checkpoint", "cuts": [["project", "p", "title", "01a1deb47100-0000-bbbbbbbbbbbbbbbb"]] }),
            json!({ "op": "checkpoint", "cuts": [["task", "t1", "notes", "01a1deb47100-0000-bbbbbbbbbbbbbbbb"], ["task", "t1", "notes", "01a1deb47100-0000-bbbbbbbbbbbbbbbb"]] }),
        ] {
            assert!(Op::from_json(&bad).is_err(), "{bad}");
        }
        // A project title is lww: a plain value, not a text op.
        assert!(matches!(
            Op::from_json(&json!({ "op": "set", "t": "project", "id": "p", "v": { "title": "P" } })).unwrap(),
            Op::Set { .. }
        ));
    }
}
