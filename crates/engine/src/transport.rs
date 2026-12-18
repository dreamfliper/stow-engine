//! In-memory transports (`docs/spec.md` §12.4-§12.5): a direct exchange (the LAN shape), a
//! relay simulation (store-and-forward by `(device, dseq)`, paged pulls, snapshots), and a shared-folder
//! simulation (each device writes only its own directory of immutable segment files). They only move
//! envelopes, summaries and snapshots, always as text, so the codecs are exercised; they never order, merge
//! or reject beyond SY33 (SY6).
//!
//! Partial behaviour is explicit and deterministic: a cap on how many changes move, a seeded shuffle of the
//! order, a cap on pull pages, a cap on folder files listed. Property tests drive these from their seeds.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::causal::{Summary, covered_by, summary_from_json};
use super::change::{Cid, Envelope};
use super::hlc::DeviceId;
use super::register::canonical_json;
use super::replica::Replica;
use super::schema::Schema;
use super::snapshot::Snapshot;

/// A small deterministic generator for shuffles (SplitMix64).
#[derive(Debug, Clone)]
pub struct Mix(pub u64);

impl Mix {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }

    pub fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            let j = self.below(i + 1);
            v.swap(i, j);
        }
    }
}

/// How much of an exchange happens.
#[derive(Debug, Clone, Default)]
pub struct Partial {
    /// At most this many changes move in each direction (an interrupted exchange).
    pub limit: Option<usize>,
    /// Shuffle the order of the changes with this seed (out-of-order arrival).
    pub shuffle: Option<u64>,
    /// Send every change twice.
    pub duplicate: bool,
}

fn through_text(envs: &[Envelope]) -> Vec<Envelope> {
    envs.iter().map(|e| Envelope::from_line(&e.to_line()).expect("a held envelope is valid")).collect()
}

fn shape(mut envs: Vec<Envelope>, p: &Partial) -> Vec<Envelope> {
    if let Some(seed) = p.shuffle {
        Mix(seed).shuffle(&mut envs);
    }
    if let Some(n) = p.limit {
        envs.truncate(n);
    }
    if p.duplicate {
        let copy = envs.clone();
        envs.extend(copy);
    }
    envs
}

/// One direction of a direct exchange: `from` sends what `to`'s summary lacks (a snapshot first when some of
/// it is known to `from` only through a snapshot). Returns the number of changes `to` delivered.
pub fn send_direct<S: Schema>(from: &Replica<S>, to: &mut Replica<S>, pt_to: u64, p: &Partial) -> usize {
    let m = from.missing_for(&to.summary());
    let mut delivered = 0;
    if m.needs_snapshot {
        let text = canonical_json(&from.snapshot().to_json());
        let snap = Snapshot::from_json(&serde_json::from_str::<Value>(&text).expect("JSON")).expect("snapshot");
        delivered += to.join(&snap, pt_to).expect("a replica's snapshot is causally closed");
    }
    delivered + to.receive(shape(through_text(&m.changes), p), pt_to).delivered
}

/// A direct exchange both ways (LAN shape).
pub fn exchange_direct<S: Schema>(a: &mut Replica<S>, b: &mut Replica<S>, pt_a: u64, pt_b: u64, p: &Partial) {
    send_direct(a, b, pt_b, p);
    send_direct(b, a, pt_a, p);
}

/// Per-change result of a relay push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushStatus {
    Stored,
    Duplicate,
    Rejected(&'static str),
}

/// The relay: an always-on peer that stores every well-formed change keyed by `cid` and returns what a
/// caller's summary lacks. It never reads a body.
#[derive(Debug, Clone, Default)]
pub struct RelaySim {
    changes: BTreeMap<Cid, (DeviceId, u64, Option<Cid>, String)>,
    snapshots: Vec<String>,
}

impl RelaySim {
    pub fn len(&self) -> usize {
        self.changes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// `POST /v1/push`: shape and hash checks only.
    pub fn push(&mut self, lines: &[String]) -> Vec<PushStatus> {
        lines
            .iter()
            .map(|l| match Envelope::from_line(l) {
                Err(e) => PushStatus::Rejected(e.code()),
                Ok(e) if self.changes.contains_key(&e.cid) => PushStatus::Duplicate,
                Ok(e) => {
                    self.changes.insert(e.cid, (e.device, e.dseq, e.prev, l.clone()));
                    PushStatus::Stored
                }
            })
            .collect()
    }

    /// `GET /v1/summary`: tips of the stored chains, counting only changes whose `prev` chain is stored or covered by
    /// a stored snapshot (a snapshot's `covers` tips anchor a chain; the real relay does the same).
    pub fn summary(&self) -> Summary {
        let mut all: Vec<(DeviceId, u64, Cid, Option<Cid>)> = self.changes.iter().map(|(c, (d, n, p, _))| (*d, *n, *c, *p)).collect();
        let anchors: Vec<(DeviceId, u64, Cid)> = self
            .snapshots
            .iter()
            .filter_map(|t| serde_json::from_str::<Value>(t).ok())
            .filter_map(|v| summary_from_json(&v["covers"]))
            .flat_map(|s| s.into_iter().flat_map(|(d, tips)| tips.into_iter().map(move |(n, c)| (d, n, c))))
            .collect();
        for (d, n, c) in &anchors {
            if !self.changes.contains_key(c) {
                all.push((*d, *n, *c, None));
            }
        }
        all.sort();
        all.dedup();
        let mut closed: BTreeSet<Cid> = anchors.iter().map(|a| a.2).collect();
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

    /// `POST /v1/pull`: the stored changes not in the `prev`-closure of `have`, in `(device, dseq, cid)` order,
    /// `limit` per page. The page token is the position after the last returned change.
    pub fn pull(&self, have: &Summary, page: Option<&str>, limit: usize) -> (Vec<String>, Option<String>) {
        let covered = covered_by(have, |c| self.changes.get(c).map(|(_, n, p, _)| (*n, *p)));
        let mut rows: Vec<(DeviceId, u64, Cid)> =
            self.changes.iter().filter(|(c, _)| !covered.contains(*c)).map(|(c, (d, n, _, _))| (*d, *n, *c)).collect();
        rows.sort();
        let start = page.and_then(|p| p.parse::<usize>().ok()).unwrap_or(0);
        let end = (start + limit.max(1)).min(rows.len());
        let lines = rows[start.min(rows.len())..end].iter().map(|(_, _, c)| self.changes[c].3.clone()).collect();
        (lines, (end < rows.len()).then(|| end.to_string()))
    }

    pub fn put_snapshot(&mut self, text: String) {
        if !self.snapshots.contains(&text) {
            self.snapshots.push(text);
        }
    }

    pub fn snapshots(&self) -> &[String] {
        &self.snapshots
    }
}

#[derive(Debug, Clone)]
pub struct RelayOpts {
    /// Changes per push request (≤ 200 on a real relay).
    pub push_batch: usize,
    /// At most this many changes are pushed (an interrupted push).
    pub max_push: Option<usize>,
    pub page_limit: usize,
    /// At most this many pull pages are read (an interrupted pull).
    pub max_pages: Option<usize>,
}

impl Default for RelayOpts {
    fn default() -> RelayOpts {
        RelayOpts { push_batch: 200, max_push: None, page_limit: 1000, max_pages: None }
    }
}

/// One replica's exchange with the relay: push what the relay lacks (a snapshot first if needed), join the
/// relay's snapshots, then pull pages against the replica's summary.
pub fn sync_relay<S: Schema>(r: &mut Replica<S>, relay: &mut RelaySim, pt: u64, o: &RelayOpts) -> usize {
    let m = r.missing_for(&relay.summary());
    if m.needs_snapshot {
        relay.put_snapshot(canonical_json(&r.snapshot().to_json()));
    }
    let mut lines: Vec<String> = m.changes.iter().map(Envelope::to_line).collect();
    if let Some(n) = o.max_push {
        lines.truncate(n);
    }
    for batch in lines.chunks(o.push_batch.max(1)) {
        relay.push(batch);
    }
    let mut delivered = 0;
    for text in relay.snapshots().to_vec() {
        let snap = Snapshot::from_json(&serde_json::from_str::<Value>(&text).expect("JSON")).expect("snapshot");
        if !snap.cids().iter().all(|c| r.index().contains(c)) {
            delivered += r.join(&snap, pt).expect("closed");
        }
    }
    let have = r.summary();
    let mut page: Option<String> = None;
    let mut pages = 0;
    loop {
        if o.max_pages.is_some_and(|m| pages >= m) {
            break;
        }
        let (lines, next) = relay.pull(&have, page.as_deref(), o.page_limit);
        pages += 1;
        let envs: Vec<Envelope> = lines.iter().map(|l| Envelope::from_line(l).expect("the relay stores valid envelopes")).collect();
        delivered += r.receive(envs, pt).delivered;
        match next {
            Some(n) => page = Some(n),
            None => break,
        }
    }
    delivered
}

/// A shared folder: `stow/<device id>/<file>`, files never modified after they are written. Envelope
/// segments are `seg-<n>.jsonl` (one envelope per line), snapshots `snapshot-<n>.json`; `<n>` counts the
/// directory's files. (§12.5 names segments by their dseq range; with forwarded changes of other devices in
/// the same segment a counter is the unambiguous name.)
#[derive(Debug, Clone, Default)]
pub struct FolderSim {
    files: BTreeMap<(String, String), String>,
}

impl FolderSim {
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    fn envelopes(&self) -> Vec<Envelope> {
        self.files
            .iter()
            .filter(|((_, n), _)| n.ends_with(".jsonl"))
            .flat_map(|(_, text)| text.lines().filter_map(|l| Envelope::from_line(l).ok()).collect::<Vec<_>>())
            .collect()
    }
}

/// Writes into the replica's own directory every change the folder lacks (own and forwarded), plus a snapshot
/// when some of them are known only through one.
pub fn publish_folder<S: Schema>(r: &Replica<S>, f: &mut FolderSim) {
    let present = f.envelopes();
    let present_cids: BTreeSet<Cid> = present.iter().map(|e| e.cid).collect();
    let mut tmp = Replica::<S>::new(r.device());
    tmp.receive(present, 0);
    let m = r.missing_for(&tmp.summary());
    let dir = r.device().to_string();
    let mut n = f.files.keys().filter(|(d, _)| *d == dir).count();
    if m.needs_snapshot {
        f.files.insert((dir.clone(), format!("snapshot-{n:06}.json")), canonical_json(&r.snapshot().to_json()));
        n += 1;
    }
    let lines: Vec<String> = m.changes.iter().filter(|e| !present_cids.contains(&e.cid)).map(Envelope::to_line).collect();
    if !lines.is_empty() {
        f.files.insert((dir, format!("seg-{n:06}.jsonl")), lines.join("\n") + "\n");
    }
}

#[derive(Debug, Clone, Default)]
pub struct FolderOpts {
    /// Read the files in this shuffled order.
    pub shuffle: Option<u64>,
    /// List at most this many files (a partial listing, as a sync tool that has not finished).
    pub max_files: Option<usize>,
}

/// Lists the folder's files and reads them (in the given order, possibly partially), joining snapshots and
/// receiving envelopes.
pub fn read_folder<S: Schema>(r: &mut Replica<S>, f: &FolderSim, pt: u64, o: &FolderOpts) -> usize {
    let mut names: Vec<&(String, String)> = f.files.keys().collect();
    if let Some(seed) = o.shuffle {
        Mix(seed).shuffle(&mut names);
    }
    if let Some(n) = o.max_files {
        names.truncate(n);
    }
    let mut delivered = 0;
    for key in names {
        let text = &f.files[key];
        if key.1.ends_with(".json") {
            let snap = Snapshot::from_json(&serde_json::from_str::<Value>(text).expect("JSON")).expect("snapshot");
            delivered += r.join(&snap, pt).expect("closed");
        } else {
            let envs: Vec<Envelope> = text.lines().filter_map(|l| Envelope::from_line(l).ok()).collect();
            delivered += r.receive(envs, pt).delivered;
        }
    }
    delivered
}
