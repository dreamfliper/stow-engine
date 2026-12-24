//! One replica of the merge engine (`docs/spec.md` §3, §12.1-§12.4, §4.5): its device id and clock,
//! the held log, causal delivery into the state, summaries, what a peer lacks, snapshots, and fork rotation.
//!
//! Pure and in memory: no file, no thread, no clock read. Physical time is passed in (`pt`, ms). A store puts
//! this behind its own writes, with drafts and sealing; here every `author` call is one sealed change.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::json;

use super::causal::{CausalIndex, Frontier, Past, Readiness, Summary, covered_by, readiness_of, summary_to_json};
use super::change::{Body, BodyCodec, ChangeError, Cid, Cut, Dep, Envelope, Header, Op};
use super::hlc::{ClockExhausted, DeviceId, Hlc, Stamp};
use super::register::{TextVersion, canonical_json};
use super::schema::{Kind, Schema};
use super::snapshot::{Snapshot, insert_closed};
use super::state::State;

/// What became of a held change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldStatus {
    /// Waiting for `prev` or a dep (SY2).
    Buffered,
    Delivered,
    /// A newer envelope version, encoding or rules version (SY80): held and forwarded, never delivered here.
    Unsupported,
    /// Malformed under rules 1, or `prev` / deps that do not match (SY33): held, reported, never delivered.
    Corrupt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReceiveReport {
    pub stored: usize,
    pub duplicate: usize,
    pub delivered: usize,
}

/// What a peer with a given summary lacks: the held changes to send, and whether some of the lacking changes
/// are known here only through a snapshot (no body), so a snapshot must go first (§12.7).
#[derive(Debug, Clone, Default)]
pub struct Missing {
    pub changes: Vec<Envelope>,
    pub needs_snapshot: bool,
}

/// A change in delivery-candidate order: `(device, dseq, cid)`.
pub type LogKey = (DeviceId, u64, Cid);

/// One page of `Missing::changes` (`Replica::missing_page`): at most `limit` of the held changes a peer lacks, in
/// `(device, dseq, cid)` order after a cursor. `needs_snapshot` is `Missing`'s, for the whole answer and the same
/// on every page. `next`: the cursor of the following page, `None` after the last one.
#[derive(Debug, Clone, Default)]
pub struct MissingPage {
    pub changes: Vec<Envelope>,
    pub needs_snapshot: bool,
    pub next: Option<LogKey>,
}

/// One call that changes a replica, with what it was given and what it gave (`Replica::record_calls`). A second
/// engine that has to do what this one did is driven with these, call by call (a replica over SQL tables, which
/// tests run beside this one). Recording changes nothing a replica computes.
#[derive(Debug, Clone)]
pub enum Call<S: Schema> {
    /// `author` / `author_body` (`stamp` is `None`: the stamp was drawn from the clock) or `author_at`.
    Author { stamp: Option<Stamp>, body: Body<S>, pt: u64, env: Envelope },
    Receive { envs: Vec<Envelope>, pt: u64, report: ReceiveReport },
    /// A whole rotation (its two changes are not recorded again as `Author`).
    Rotate { new: DeviceId, pt: u64 },
    /// `join`: the snapshot, and how many buffered changes were delivered afterwards. `None`: the snapshot was
    /// refused (its headers are not causally closed over this replica's) and nothing changed.
    Join { snap: Box<Snapshot<S>>, pt: u64, delivered: Option<usize> },
    Prune { cids: Vec<Cid>, pruned: usize },
    SetGc(bool),
}

/// A recorded call and the replica's device section right after it.
#[derive(Debug, Clone)]
pub struct Recorded<S: Schema> {
    pub call: Call<S>,
    pub device: DeviceId,
    pub hlc: Hlc,
    pub next_dseq: u64,
    pub tip: Option<Cid>,
}

/// The log a replica delivers from and into: the delivered headers with their causal pasts, and the held
/// envelopes with their statuses. Point reads and one cursor; nothing here iterates the log, so it can be a set
/// of tables as well as the maps of `MemLog`. Everything of `Replica` that is generic over `Log` (delivery,
/// authoring, own-chain adoption, rotation, stability) exists once for every log.
pub trait Log: Past {
    /// `cid` is delivered.
    fn contains(&self, cid: &Cid) -> bool;
    /// The header of a delivered change.
    fn header(&self, cid: &Cid) -> Option<Cow<'_, Header>>;
    /// Whether a held change can be delivered now (SY2, SY33).
    fn readiness(&self, h: &Header) -> Readiness {
        readiness_of(h, |c| self.header(c).map(|h| (h.device, h.dseq)))
    }
    /// Adds a delivered change (the caller has checked `readiness == Ready`); computes and keeps its frontier
    /// (`causal::frontier_for`). A change that is already delivered is left as it is.
    fn insert(&mut self, h: Header);
    /// The frontier of a delivered change's causal past.
    fn frontier(&self, w: &Cid) -> Option<Cow<'_, Frontier>>;
    /// The delivered tips: per device, delivered changes that no delivered change has as `prev`.
    fn tips(&self) -> Summary;
    /// The delivered changes of `device` at `dseq`, in `cid` order (more than one is a fork, SY40).
    fn level(&self, device: &DeviceId, dseq: u64) -> Vec<Cid>;
    /// SY40: devices with two delivered changes at one `dseq`.
    fn forked_devices(&self) -> Cow<'_, BTreeSet<DeviceId>>;

    /// A held envelope (its body is here), whatever its status.
    fn envelope(&self, cid: &Cid) -> Option<Cow<'_, Envelope>>;
    /// Holds an envelope that is neither held nor delivered, as buffered.
    fn hold(&mut self, env: Envelope);
    /// The recorded status of a held change. A delivered change may have none (its body was pruned, or it is
    /// known through a snapshot only): `Replica::status` is the one to ask.
    fn status(&self, cid: &Cid) -> Option<HeldStatus>;
    /// Records what became of a held change; `error` (kept when `None`) says why it is corrupt.
    fn set_status(&mut self, cid: &Cid, status: HeldStatus, error: Option<String>);
    fn error(&self, cid: &Cid) -> Option<String>;
    /// The delivery cursor: the first buffered change after `after` in `(device, dseq, cid)` order whose `prev`
    /// is absent or delivered, as of this call. A change whose `prev` is not delivered could only be told to
    /// wait, so leaving it out changes no delivery (`Replica::deliver_ready`).
    fn next_buffered(&self, after: Option<&LogKey>) -> Option<LogKey>;
    /// Drops the body of a held change together with its status and error (§12.8); false when it was not held.
    fn remove_body(&mut self, cid: &Cid) -> bool;
}

/// The log in memory: the causal index of the delivered set and maps of the held envelopes. With `Replica` it is
/// the reference engine every other log is compared with.
#[derive(Debug, Clone, Default)]
pub struct MemLog {
    index: CausalIndex,
    held: BTreeMap<Cid, Envelope>,
    status: BTreeMap<Cid, HeldStatus>,
    errors: BTreeMap<Cid, String>,
    /// The held changes whose status is `Buffered`, in delivery-candidate order (derived from `status` and `held`).
    buffered: BTreeSet<LogKey>,
}

impl MemLog {
    fn key(&self, cid: &Cid) -> Option<LogKey> {
        self.held.get(cid).map(|e| (e.device, e.dseq, e.cid))
    }
}

impl Past for MemLog {
    fn in_past(&self, d: &Cid, w: &Cid) -> bool {
        self.index.in_past(d, w)
    }
}

impl Log for MemLog {
    fn contains(&self, cid: &Cid) -> bool {
        self.index.contains(cid)
    }

    fn header(&self, cid: &Cid) -> Option<Cow<'_, Header>> {
        self.index.header(cid).map(Cow::Borrowed)
    }

    fn readiness(&self, h: &Header) -> Readiness {
        self.index.readiness(h)
    }

    fn insert(&mut self, h: Header) {
        self.index.insert(h);
    }

    fn frontier(&self, w: &Cid) -> Option<Cow<'_, Frontier>> {
        self.index.frontier(w).map(Cow::Borrowed)
    }

    fn tips(&self) -> Summary {
        self.index.tips()
    }

    fn level(&self, device: &DeviceId, dseq: u64) -> Vec<Cid> {
        self.index.levels(device).and_then(|l| l.get(&dseq)).map(|cs| cs.iter().copied().collect()).unwrap_or_default()
    }

    fn forked_devices(&self) -> Cow<'_, BTreeSet<DeviceId>> {
        Cow::Borrowed(self.index.forked_devices())
    }

    fn envelope(&self, cid: &Cid) -> Option<Cow<'_, Envelope>> {
        self.held.get(cid).map(Cow::Borrowed)
    }

    fn hold(&mut self, env: Envelope) {
        self.buffered.insert((env.device, env.dseq, env.cid));
        self.status.insert(env.cid, HeldStatus::Buffered);
        self.held.insert(env.cid, env);
    }

    fn status(&self, cid: &Cid) -> Option<HeldStatus> {
        self.status.get(cid).copied()
    }

    fn set_status(&mut self, cid: &Cid, status: HeldStatus, error: Option<String>) {
        if let Some(key) = self.key(cid) {
            if status == HeldStatus::Buffered {
                self.buffered.insert(key);
            } else {
                self.buffered.remove(&key);
            }
        }
        self.status.insert(*cid, status);
        if let Some(e) = error {
            self.errors.insert(*cid, e);
        }
    }

    fn error(&self, cid: &Cid) -> Option<String> {
        self.errors.get(cid).cloned()
    }

    fn next_buffered(&self, after: Option<&LogKey>) -> Option<LogKey> {
        use std::ops::Bound::{Excluded, Unbounded};
        let from = after.map_or(Unbounded, Excluded);
        self.buffered.range((from, Unbounded)).find(|(_, _, c)| self.held[c].prev.is_none_or(|p| self.index.contains(&p))).copied()
    }

    fn remove_body(&mut self, cid: &Cid) -> bool {
        let Some(e) = self.held.remove(cid) else { return false };
        self.buffered.remove(&(e.device, e.dseq, e.cid));
        self.status.remove(cid);
        self.errors.remove(cid);
        true
    }
}

#[derive(Debug, Clone)]
pub struct Replica<S: Schema, L: Log = MemLog> {
    device: DeviceId,
    hlc: Hlc,
    next_dseq: u64,
    tip: Option<Cid>,
    log: L,
    state: State<S>,
    /// GC-2 is applied (versions a checkpoint makes absent are removed). Off only for P11's twin, which keeps every
    /// version and must project the same.
    gc: bool,
    /// The calls made since `take_calls`, when they are recorded (`record_calls`).
    calls: Option<Vec<Recorded<S>>>,
    /// The application's body encoding (`set_codec`); none: `json-v1`.
    codec: Option<Arc<dyn BodyCodec>>,
}

/// What GC-1's stability needs: the members (§4.6) other than this device, with their delivered tips.
pub struct Stability<'a> {
    log: &'a dyn Log,
    others: Vec<Vec<Cid>>,
}

impl Stability<'_> {
    /// Baquero et al.'s causal stability as §12.8 uses it: every other member's latest delivered change has `c` in
    /// its causal past (this device has it delivered). With a fork, any branch's tip counts.
    pub fn covers(&self, c: &Cid) -> bool {
        self.log.contains(c) && self.others.iter().all(|tips| tips.iter().any(|t| self.log.in_past(c, t)))
    }
}

/// GC-1 for one text register (`Replica::checkpoint_cuts` has the rule and its restrictions): the stamp of the cut
/// and how many versions it makes absent, or `None` when the register gets no cut. `stable` = the version's change
/// is causally stable (`Stability::covers`); `referenced` = a version of another row names this stamp of this field
/// as a parent. The caller has left out the rows in a lineage.
pub fn register_cut(versions: &BTreeSet<TextVersion>, stable: &dyn Fn(&Cid) -> bool, referenced: &dyn Fn(Stamp) -> bool) -> Option<(Stamp, usize)> {
    if versions.len() < 2 {
        return None;
    }
    let list: Vec<_> = versions.iter().collect();
    let by_stamp: BTreeMap<_, usize> = list.iter().enumerate().map(|(i, v)| (v.stamp, i)).collect();
    if by_stamp.len() != list.len() {
        return None;
    }
    // In-row ancestry (strict), by a walk over parent stamps found in the row.
    let anc: Vec<BTreeSet<usize>> = (0..list.len())
        .map(|i| {
            let mut out = BTreeSet::new();
            let mut todo: Vec<usize> = list[i].parents.iter().filter_map(|p| by_stamp.get(p).copied()).collect();
            while let Some(j) = todo.pop() {
                if out.insert(j) {
                    todo.extend(list[j].parents.iter().filter_map(|p| by_stamp.get(p).copied()));
                }
            }
            out
        })
        .collect();
    let mut order: Vec<usize> = (0..list.len()).collect();
    order.sort_by(|a, b| list[*b].stamp.cmp(&list[*a].stamp));
    for &s in &order {
        if !stable(&list[s].dot) {
            continue;
        }
        if !(0..list.len()).all(|v| v == s || anc[s].contains(&v) || anc[v].contains(&s)) {
            continue;
        }
        let below = &anc[s];
        // The stamp test of GC-2 must name exactly these: the versions with a smaller stamp are the strict
        // ancestors, as sets. Comparing counts was not enough: the receive bound (SY22) can give a
        // descendant a smaller stamp than the cut while an ancestor has a greater one, and the counts still
        // match (property P11, seeds 13000054 and 77777780).
        let exact = (0..list.len()).all(|v| (list[v].stamp < list[s].stamp) == below.contains(&v));
        let cut = !below.is_empty() && exact && below.iter().all(|v| !referenced(list[*v].stamp));
        return cut.then(|| (list[s].stamp, below.len()));
    }
    None
}

/// GC-1's cross-row references (`checkpoint_cuts`): `(field, stamp)` for every parent stamp a text version names
/// that its own register does not hold, except a parent below a delivered cut of that same register. Such a parent
/// is absent (GC-2: "parent links to them are ignored by every rule"): the register's own checkpoint collapsed it.
/// Counted as a reference, it blocked every other row whose version has the same stamp (the rows one change wrote:
/// a coalesced seal, a migration's seed) once the first of them collapsed.
/// Cross-row parents arise in a TX1 lineage, whose rows are never cut, so a parent of another row is not below a
/// cut of the naming register while the lineage holds; were it so, the reference would go uncounted, which only
/// loosens one of the author's conservative restrictions.
pub fn text_refs<S: Schema>(st: &State<S>) -> BTreeSet<(String, Stamp)> {
    let mut floor: BTreeMap<(S::Entity, &str, &str), Stamp> = BTreeMap::new();
    for cut in st.checkpoints.values().flatten() {
        let e = floor.entry((cut.t, cut.id.as_str(), cut.field.as_str())).or_insert(cut.stamp);
        *e = (*e).max(cut.stamp);
    }
    let mut refs: BTreeSet<(String, Stamp)> = BTreeSet::new();
    for (key, row) in &st.rows {
        for (f, vs) in &row.text {
            let own: BTreeSet<_> = vs.iter().map(|v| v.stamp).collect();
            let below = floor.get(&(key.0, key.1.as_str(), f.as_str())).copied();
            for v in vs {
                refs.extend(v.parents.iter().filter(|p| !own.contains(p) && below.is_none_or(|c| **p >= c)).map(|p| (f.clone(), *p)));
            }
        }
    }
    refs
}

impl<S: Schema> Replica<S> {
    pub fn new(device: DeviceId) -> Replica<S> {
        Replica::with_log(device, Hlc::default(), 1, None, MemLog::default(), State::default())
    }

    pub fn index(&self) -> &CausalIndex {
        &self.log.index
    }

    pub fn held(&self) -> &BTreeMap<Cid, Envelope> {
        &self.log.held
    }

    pub fn delivered(&self) -> BTreeSet<Cid> {
        self.log.index.cids().copied().collect()
    }

    /// A replica read back from storage: its device section, the delivered headers (the causal
    /// index), the held envelopes and the state. Held changes that are not delivered are offered for delivery
    /// again (they normally wait for a missing change). Fails when the headers are not causally closed or the
    /// tip does not match them.
    #[allow(clippy::too_many_arguments)]
    pub fn restore(
        device: DeviceId,
        hlc: Hlc,
        next_dseq: u64,
        tip: Option<Cid>,
        headers: &[Header],
        held: Vec<Envelope>,
        state: State<S>,
    ) -> Result<Replica<S>, String> {
        let mut index = CausalIndex::default();
        if !insert_closed(&mut index, headers) {
            return Err("the delivered headers are not causally closed".into());
        }
        match tip {
            None if next_dseq != 1 => return Err("next_dseq must be 1 without a tip".into()),
            Some(t) => match index.header(&t) {
                Some(h) if h.device == device && h.dseq + 1 == next_dseq => {}
                _ => return Err("the tip is not this device's delivered change next_dseq - 1".into()),
            },
            None => {}
        }
        let mut r = Replica::with_log(device, hlc, next_dseq, tip, MemLog { index, ..MemLog::default() }, state);
        for e in held {
            let (cid, delivered) = (e.cid, r.log.index.contains(&e.cid));
            r.log.hold(e);
            if delivered {
                r.log.set_status(&cid, HeldStatus::Delivered, None);
            }
        }
        let pt = r.hlc.l;
        r.deliver_ready(pt);
        Ok(r)
    }

    /// The changes known here that `summary`'s owner is known to hold (the `prev`-closure of its tips, §12.4).
    pub fn covered(&self, summary: &Summary) -> BTreeSet<Cid> {
        covered_by(summary, |c| self.known_header(c))
    }

    fn known_header(&self, c: &Cid) -> Option<(u64, Option<Cid>)> {
        self.log.index.header(c).map(|h| (h.dseq, h.prev)).or_else(|| self.log.held.get(c).map(|e| (e.dseq, e.prev)))
    }

    /// The summary this replica advertises (§12.4): per device, the tips of the known changes (held or
    /// delivered) whose whole `prev` chain is known. A change held beyond a gap is not advertised, so a peer's
    /// `prev`-closure of a tip never claims a change this replica lacks.
    pub fn summary(&self) -> Summary {
        let mut closed: BTreeSet<Cid> = BTreeSet::new();
        let mut all: Vec<(DeviceId, u64, Cid, Option<Cid>)> =
            self.log.held.values().map(|e| (e.device, e.dseq, e.cid, e.prev)).collect();
        all.extend(self.log.index.headers().map(|h| (h.device, h.dseq, h.cid, h.prev)));
        all.sort();
        all.dedup();
        for (_, _, c, p) in &all {
            if p.is_none_or(|p| closed.contains(&p)) {
                closed.insert(*c);
            }
        }
        let has_child: BTreeSet<Cid> = all.iter().filter(|x| closed.contains(&x.2)).filter_map(|x| x.3).collect();
        let mut out = Summary::new();
        for (d, n, c, _) in all {
            if closed.contains(&c) && !has_child.contains(&c) {
                out.entry(d).or_default().insert((n, c));
            }
        }
        out
    }

    /// The held changes that were not delivered for their encoding or rules (`Unsupported`) are buffered again and
    /// offered for delivery: what a caller does after `set_codec` gave this replica the means to read them.
    /// Returns how many were delivered.
    pub fn reoffer(&mut self, pt: u64) -> usize {
        let again: Vec<Cid> = self.log.status.iter().filter(|(c, s)| **s == HeldStatus::Unsupported && self.log.held.contains_key(c)).map(|(c, _)| *c).collect();
        for c in &again {
            self.log.set_status(c, HeldStatus::Buffered, None);
        }
        self.deliver_ready(pt)
    }

    /// §12.4: every known change not in the `prev`-closure of the peer summary's tips, in `(device, dseq, cid)`
    /// order.
    pub fn missing_for(&self, peer: &Summary) -> Missing {
        self.missing(peer, false)
    }

    /// `missing_for` against the relay. A relay tip not known here (a change this replica has not pulled
    /// yet) cannot be walked, so the closure misses the whole chain below it. Changes with a body are sent anyway (the
    /// relay answers `duplicate`); a change whose body was pruned (§12.8) does not ask for a snapshot when the relay has
    /// a later change of the same device that is unknown here: it was pruned only once the relay covered it, the
    /// relay's summary is gap-closed and never loses a header, and the next exchange, which knows the tip, decides
    /// exactly. Without this, every exchange after another device's push uploaded a full snapshot. Not for direct
    /// peers, whose summaries count buffered changes (P5 holds the transports to one behaviour, `missing_for`).
    pub fn missing_for_relay(&self, relay: &Summary) -> Missing {
        self.missing(relay, true)
    }

    fn missing(&self, peer: &Summary, relay: bool) -> Missing {
        let covered = covered_by(peer, |c| self.known_header(c));
        let mut unknown_tip: BTreeMap<DeviceId, u64> = BTreeMap::new();
        if relay {
            for (d, tips) in peer {
                for (n, c) in tips {
                    if self.known_header(c).is_none() {
                        let e = unknown_tip.entry(*d).or_default();
                        *e = (*e).max(*n);
                    }
                }
            }
        }
        let mut known: Vec<(DeviceId, u64, Cid)> = self.log.held.values().map(|e| (e.device, e.dseq, e.cid)).collect();
        known.extend(self.log.index.headers().map(|h| (h.device, h.dseq, h.cid)));
        known.sort();
        known.dedup();
        let mut m = Missing::default();
        for (d, n, c) in known {
            if covered.contains(&c) {
                continue;
            }
            match self.log.held.get(&c) {
                Some(e) => m.changes.push(e.clone()),
                None if unknown_tip.get(&d).is_some_and(|t| *t > n) => {}
                None => m.needs_snapshot = true,
            }
        }
        m
    }

    /// `missing_for_relay` (`relay`) or `missing_for`, one page of it: the changes after `after`, at most `limit`
    /// (at least one). A store that keeps its log in tables answers the same question without holding every
    /// lacking envelope at once; this is what its pages are compared with.
    pub fn missing_page(&self, peer: &Summary, relay: bool, after: Option<&LogKey>, limit: usize) -> MissingPage {
        let all = self.missing(peer, relay);
        let mut rest = all.changes.into_iter().filter(|e| after.is_none_or(|a| (e.device, e.dseq, e.cid) > *a));
        let changes: Vec<Envelope> = rest.by_ref().take(limit.max(1)).collect();
        let next = if rest.next().is_some() { changes.last().map(|e| (e.device, e.dseq, e.cid)) } else { None };
        MissingPage { changes, needs_snapshot: all.needs_snapshot, next }
    }

    pub fn snapshot(&self) -> Snapshot<S> {
        Snapshot { headers: self.log.index.headers().cloned().collect(), state: self.state.clone() }
    }

    /// Joins a snapshot (§12.7): the state becomes the join, the covered changes count as delivered, and
    /// buffered changes that became ready are delivered. Refuses a snapshot whose headers are not causally
    /// closed. Returns the number of changes delivered afterwards.
    pub fn join(&mut self, snap: &Snapshot<S>, pt: u64) -> Result<usize, String> {
        let mut ix = self.log.index.clone();
        if !insert_closed(&mut ix, &snap.headers) {
            if self.calls.is_some() {
                self.note(Call::Join { snap: Box::new(snap.clone()), pt, delivered: None });
            }
            return Err("snapshot headers are not causally closed".into());
        }
        let theirs = snap.cids();
        let adds = ix.len() > self.log.index.len();
        let joined = {
            let mine = &self.log.index;
            self.state.join(&snap.state, &|c: &Cid| mine.contains(c), &|c: &Cid| theirs.contains(c))
        };
        self.log.index = ix;
        self.state = joined;
        if self.gc {
            self.state.collapse(&self.log.index, None);
        }
        // SY22 for a snapshot: receive its greatest stamp, when it brought anything new.
        if adds && let Some(max) = snap.headers.iter().map(|h| h.hlc).max() {
            let _ = self.hlc.receive(max, pt);
        }
        for c in &theirs {
            if self.log.status(c).is_some() {
                self.log.set_status(c, HeldStatus::Delivered, None);
            }
        }
        self.adopt_own_chain();
        let delivered = self.deliver_ready(pt);
        if self.calls.is_some() {
            self.note(Call::Join { snap: Box::new(snap.clone()), pt, delivered: Some(delivered) });
        }
        Ok(delivered)
    }

    /// §12.8 acks: a member that wrote nothing since its delivered set gained another device's change with ops
    /// seals an empty change, at most once per `interval_ms` (its own last change's age). Acks carry no ops, so they
    /// never cause acks. A change known only through a snapshot (no body here) counts as having ops.
    pub fn needs_ack(&self, pt: u64, interval_ms: u64) -> bool {
        if !self.members().contains(&self.device) || self.members().len() < 2 {
            return false;
        }
        let Some(tip) = self.tip else { return false };
        let Some(th) = self.log.index.header(&tip) else { return false };
        if pt < th.hlc.l().saturating_add(interval_ms) {
            return false;
        }
        let unseen = |c: &Cid| self.log.index.header(c).is_some_and(|h| h.device != self.device) && !self.log.index.in_past(c, &tip);
        for (_, tips) in self.log.index.tips() {
            for (_, c) in tips {
                if unseen(&c) && !self.log.held.contains_key(&c) {
                    return true;
                }
            }
        }
        self.log.held.keys().filter(|c| unseen(c)).any(|c| self.decode(&self.log.held[c]).ok().flatten().is_none_or(|b| !b.ops.is_empty()))
    }

    /// The stable frontier (Baquero et al.'s `low`) as a summary: per device, the stable changes with no stable
    /// child. Its `prev`-closure is exactly the stable set (stability is closed under the causal past).
    pub fn stable_frontier(&self) -> Summary {
        let mut out = Summary::new();
        let Some(stable) = self.stability() else { return out };
        let ok: BTreeSet<Cid> = self.log.index.cids().filter(|c| stable.covers(c)).copied().collect();
        let parents: BTreeSet<Cid> = ok.iter().filter_map(|c| self.log.index.header(c).and_then(|h| h.prev)).collect();
        for c in &ok {
            if !parents.contains(c) {
                let h = self.log.index.header(c).expect("delivered");
                out.entry(h.device).or_default().insert((h.dseq, *c));
            }
        }
        out
    }

    /// §12.8: delivered held changes whose bodies may go: every member's latest delivered change covers them, this
    /// device's own included (so a change it has not written anything after keeps its body, and `needs_ack` can still
    /// read it), and either in `relay_has` (the relay's summary covers them) or, with no relay, sealed at least
    /// `keep_ms` before `pt`. Buffered, unsupported and corrupt changes are never pruned (they must still be forwarded).
    pub fn prunable(&self, relay_has: Option<&BTreeSet<Cid>>, pt: u64, keep_ms: u64) -> Vec<Cid> {
        let Some(stable) = self.stability() else { return Vec::new() };
        let Some(tip) = self.tip else { return Vec::new() };
        self.log.held
            .iter()
            .filter(|(c, _)| self.log.index.contains(c) && self.log.index.in_past(c, &tip) && stable.covers(c))
            .filter(|(c, e)| match relay_has {
                Some(r) => r.contains(c),
                None => pt >= e.hlc.l().saturating_add(keep_ms),
            })
            .map(|(c, _)| *c)
            .collect()
    }

}

impl<S: Schema, L: Log> Replica<S, L> {
    /// A replica over a log that already holds what `state` was computed from: `tip` and `next_dseq` are this
    /// device's, as the caller read them (`Replica::restore` checks them for the log in memory).
    pub fn with_log(device: DeviceId, hlc: Hlc, next_dseq: u64, tip: Option<Cid>, log: L, state: State<S>) -> Replica<S, L> {
        Replica { device, hlc, next_dseq, tip, log, state, gc: true, calls: None, codec: None }
    }

    /// From now on this replica seals its changes through `codec` and reads the bodies the codec opens; `None`:
    /// `json-v1` again. A change already held as unsupported stays so until `reoffer` (or the store's own).
    pub fn set_codec(&mut self, codec: Option<Arc<dyn BodyCodec>>) {
        self.codec = codec;
    }

    pub fn codec(&self) -> Option<&Arc<dyn BodyCodec>> {
        self.codec.as_ref()
    }

    /// `Envelope::decode_body_with` this replica's codec.
    pub fn decode(&self, env: &Envelope) -> Result<Option<Body<S>>, ChangeError> {
        env.decode_body_with(self.codec.as_deref())
    }

    /// From now on every call that changes this replica is kept (`Call`) until `take_calls` fetches it. A clone
    /// keeps recording, with a copy of what was not fetched yet.
    pub fn record_calls(&mut self) {
        self.calls.get_or_insert_default();
    }

    /// The recorded calls since the last `take_calls`, oldest first; empty when nothing is recorded.
    pub fn take_calls(&mut self) -> Vec<Recorded<S>> {
        self.calls.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn note(&mut self, call: Call<S>) {
        let (device, hlc, next_dseq, tip) = (self.device, self.hlc, self.next_dseq, self.tip);
        if let Some(calls) = &mut self.calls {
            calls.push(Recorded { call, device, hlc, next_dseq, tip });
        }
    }

    pub fn device(&self) -> DeviceId {
        self.device
    }

    pub fn hlc(&self) -> Hlc {
        self.hlc
    }

    pub fn next_dseq(&self) -> u64 {
        self.next_dseq
    }

    pub fn tip(&self) -> Option<Cid> {
        self.tip
    }

    pub fn log(&self) -> &L {
        &self.log
    }

    pub fn log_mut(&mut self) -> &mut L {
        &mut self.log
    }

    pub fn state(&self) -> &State<S> {
        &self.state
    }

    /// Puts `s` in the place of the state and returns the state that was there. A store that keeps the state
    /// elsewhere hands in the part an operation touches, runs the operation, and takes the result back.
    pub fn swap_state(&mut self, s: State<S>) -> State<S> {
        std::mem::replace(&mut self.state, s)
    }

    pub fn status(&self, cid: &Cid) -> Option<HeldStatus> {
        if self.log.contains(cid) { Some(HeldStatus::Delivered) } else { self.log.status(cid) }
    }

    pub fn error(&self, cid: &Cid) -> Option<String> {
        self.log.error(cid)
    }

    /// SY40, seen from this replica: its own device id has two delivered changes at one `dseq`.
    pub fn own_fork(&self) -> bool {
        self.log.forked_devices().contains(&self.device)
    }

    /// Seals one change with `ops` (SY25: one stamp, `Hlc::local(pt)`; SY30/SY31: next `dseq`, `prev` = tip;
    /// SY35: `deps` = every delivered tip not in the past of `prev`) and delivers it locally.
    pub fn author(&mut self, ops: Vec<Op<S>>, pt: u64) -> Result<Envelope, ClockExhausted> {
        self.author_body(Body::new(ops), pt)
    }

    pub fn author_body(&mut self, body: Body<S>, pt: u64) -> Result<Envelope, ClockExhausted> {
        let stamp = self.hlc.local(pt, self.device)?;
        let env = self.seal_at(stamp, &body, pt);
        if self.calls.is_some() {
            self.note(Call::Author { stamp: None, body, pt, env: env.clone() });
        }
        Ok(env)
    }

    /// Seals one change with a stamp the caller drew from this replica's clock (the store's drafts, §12.1: the
    /// sealed change takes its last draft's stamp) and delivers it locally. The clock is not touched.
    pub fn author_at(&mut self, stamp: Stamp, body: Body<S>, pt: u64) -> Envelope {
        let env = self.seal_at(stamp, &body, pt);
        if self.calls.is_some() {
            self.note(Call::Author { stamp: Some(stamp), body, pt, env: env.clone() });
        }
        env
    }

    fn seal_at(&mut self, stamp: Stamp, body: &Body<S>, pt: u64) -> Envelope {
        let mut deps = Vec::new();
        for (dev, tips) in self.log.tips() {
            for (n, c) in tips {
                if Some(c) == self.tip || self.tip.is_some_and(|p| self.log.in_past(&c, &p)) {
                    continue;
                }
                deps.push(Dep { device: dev, dseq: n, cid: c });
            }
        }
        let env = Envelope::seal_with(self.codec.as_deref(), self.device, self.next_dseq, self.tip, deps, stamp, body);
        self.log.hold(env.clone());
        // Ready by construction: prev is the tip and every dep is delivered.
        if let Ok(Some(b)) = self.decode(&env) {
            self.deliver(&env.header(), &b, pt, false);
        } else {
            self.log.set_status(&env.cid, HeldStatus::Unsupported, None);
        }
        env
    }

    /// This replica's clock (the store draws one stamp per draft from it, SY21).
    pub fn hlc_mut(&mut self) -> &mut Hlc {
        &mut self.hlc
    }

    /// Stores received changes (dedup by `cid`, SY33) and delivers every change that became ready (§12.3).
    pub fn receive(&mut self, envs: impl IntoIterator<Item = Envelope>, pt: u64) -> ReceiveReport {
        let mut r = ReceiveReport::default();
        let mut given = self.calls.is_some().then(Vec::new);
        for e in envs {
            if let Some(given) = &mut given {
                given.push(e.clone());
            }
            if self.log.envelope(&e.cid).is_some() || self.log.contains(&e.cid) {
                r.duplicate += 1;
                continue;
            }
            self.log.hold(e);
            r.stored += 1;
        }
        r.delivered = self.deliver_ready(pt);
        if let Some(envs) = given {
            self.note(Call::Receive { envs, pt, report: r });
        }
        r
    }

    /// Delivers buffered changes until none is ready; returns how many were delivered. One pass takes the
    /// candidates in `(device, dseq, cid)` order through the log's cursor; a change that becomes ready behind the
    /// cursor (a dep delivered later in the pass) waits for the next pass.
    pub fn deliver_ready(&mut self, pt: u64) -> usize {
        let mut delivered = 0;
        loop {
            let mut progressed = false;
            let mut cursor: Option<LogKey> = None;
            while let Some(key) = self.log.next_buffered(cursor.as_ref()) {
                cursor = Some(key);
                let c = key.2;
                if self.log.contains(&c) {
                    self.log.set_status(&c, HeldStatus::Delivered, None);
                    continue;
                }
                let Some(env) = self.log.envelope(&c) else { continue };
                let h = env.header();
                match self.log.readiness(&h) {
                    Readiness::Waiting => {}
                    Readiness::Corrupt(e) => self.log.set_status(&c, HeldStatus::Corrupt, Some(e)),
                    Readiness::Ready => match self.decode(&env) {
                        Ok(None) => self.log.set_status(&c, HeldStatus::Unsupported, None),
                        Err(e) => self.log.set_status(&c, HeldStatus::Corrupt, Some(e.code().to_string())),
                        Ok(Some(body)) => {
                            self.deliver(&h, &body, pt, true);
                            delivered += 1;
                            progressed = true;
                        }
                    },
                }
            }
            if !progressed {
                return delivered;
            }
        }
    }

    fn deliver(&mut self, h: &Header, body: &Body<S>, pt: u64, remote: bool) {
        self.log.insert(h.clone());
        if remote {
            // SY22. An exhausted clock keeps its value; the next local event reports the error.
            let _ = self.hlc.receive(h.hlc, pt);
        }
        self.state.apply(h, body, &self.log);
        if self.gc && body.ops.iter().any(|o| matches!(o, Op::Checkpoint { cuts } if !cuts.is_empty())) {
            self.state.collapse(&self.log, Some(&h.cid));
        }
        self.log.set_status(&h.cid, HeldStatus::Delivered, None);
        self.adopt_own_chain();
    }

    /// SY41: delivered changes of this device that extend its tip are adopted (a restored file catching up).
    pub fn adopt_own_chain(&mut self) {
        loop {
            let next = self.log.level(&self.device, self.next_dseq).into_iter().find(|c| self.log.header(c).is_some_and(|h| h.prev == self.tip));
            match next {
                Some(c) => {
                    self.tip = Some(c);
                    self.next_dseq += 1;
                }
                None => return,
            }
        }
    }

    pub fn delivered_tips(&self) -> Summary {
        self.log.tips()
    }

    /// SY43: rotation after a fork. Draws `new` as the device id, seals `hello` under it (as `dseq` 1 its deps
    /// cover every delivered tip, both branches included), then `retire {old}`.
    pub fn rotate(&mut self, new: DeviceId, pt: u64) -> Result<(), ClockExhausted> {
        // The two changes are part of the one recorded call.
        let calls = self.calls.take();
        let done = self.rotate_to(new, pt);
        self.calls = calls;
        if done.is_ok() {
            self.note(Call::Rotate { new, pt });
        }
        done
    }

    fn rotate_to(&mut self, new: DeviceId, pt: u64) -> Result<(), ClockExhausted> {
        let old = self.device;
        self.device = new;
        self.next_dseq = 1;
        self.tip = None;
        self.adopt_own_chain();
        self.author(vec![Op::Hello], pt)?;
        self.author(vec![Op::Retire { device: old }], pt)?;
        Ok(())
    }

    // ---- garbage collection (§7.16, §12.8) ------ --------------------------------------------------------

    /// P11's twin: a replica that delivers checkpoints but never removes a version.
    pub fn set_gc(&mut self, on: bool) {
        self.gc = on;
        self.note(Call::SetGc(on));
    }

    /// §4.6: devices with a delivered `hello` and no delivered `retire`.
    pub fn members(&self) -> BTreeSet<DeviceId> {
        self.state.hellos.keys().filter(|d| !self.state.retired.contains_key(d)).copied().collect()
    }

    /// Stability as seen here; `None` when this device is not a member (it writes no checkpoint then).
    pub fn stability(&self) -> Option<Stability<'_>> {
        let members = self.members();
        if !members.contains(&self.device) {
            return None;
        }
        let tips = self.log.tips();
        let others = members.iter().filter(|d| **d != self.device).map(|d| tips.get(d).map(|t| t.iter().map(|(_, c)| *c).collect()).unwrap_or_default()).collect();
        Some(Stability { log: &self.log, others })
    }

    /// GC-1 as its author computes it: per text register, the latest stable version that every version of the
    /// register is an ancestor-or-self or a descendant-or-self of, where that leaves at least one version below it.
    /// Returns the cuts (sorted) and how many versions they make absent. Conservative where the spec's definition
    /// reaches across rows (each restriction keeps a register whole, which GC allows: collapse is optional):
    /// - ancestry is followed within the register's own row; a register whose versions share a stamp (a fork,
    ///   SY42) is skipped;
    /// - rows in a lineage (TX1: a `split_from`, the target of one, a purged row, a purge's successor) are skipped,
    ///   and so is a version that a version of another row names as a parent (its text may be another row's base);
    ///   a parent below a delivered cut of the naming register is absent and not counted (`text_refs`).
    pub fn checkpoint_cuts(&self) -> (Vec<Cut<S>>, usize) {
        let Some(stable) = self.stability() else { return (Vec::new(), 0) };
        let st = &self.state;
        let mut skip: BTreeSet<(S::Entity, String)> = st.tombstones.keys().cloned().collect();
        for ts in st.tombstones.values() {
            skip.extend(ts.iter().filter_map(|t| t.successor.clone()));
        }
        for (key, row) in &st.rows {
            S::pin(key, row, &mut skip);
        }
        let refs = text_refs(st);
        let mut cuts = Vec::new();
        let mut absent = 0;
        for (key, row) in &st.rows {
            if skip.contains(key) {
                continue;
            }
            for (f, vs) in &row.text {
                if let Some((stamp, below)) = register_cut(vs, &|c| stable.covers(c), &|s| refs.contains(&(f.clone(), s))) {
                    cuts.push(Cut { t: key.0, id: key.1.clone(), field: <S::Text>::parse(f).expect("a text field"), stamp });
                    absent += below;
                }
            }
        }
        cuts.sort();
        (cuts, absent)
    }

    /// Drops held bodies of delivered changes (§12.8). The headers stay in the causal index, so summaries, causal
    /// tests and `prev` checks are unchanged; a peer that lacks one of them is sent a snapshot (`missing_for`).
    pub fn prune_held(&mut self, cids: &[Cid]) -> usize {
        let mut n = 0;
        for c in cids {
            if self.log.contains(c) && self.log.remove_body(c) {
                n += 1;
            }
        }
        if self.calls.is_some() {
            self.note(Call::Prune { cids: cids.to_vec(), pruned: n });
        }
        n
    }

    /// What the application reads (`Schema::project`).
    pub fn projection(&self, ctx: S::Context<'_>) -> S::Projection {
        S::project(&self.state, &self.log, ctx)
    }

    /// The canonical state (SY1, P1): the delivered tips and the state, as canonical JSON.
    pub fn canonical_state(&self) -> String {
        canonical_json(&json!({ "covers": summary_to_json(&self.log.tips()), "state": self.state.to_json() }))
    }
}
