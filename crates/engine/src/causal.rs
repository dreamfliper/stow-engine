//! Causal metadata of the delivered set (`docs/spec.md` §4.3-§4.5, SY2, SY30-SY42): per-device
//! chains, the index `dseq → cid`, the causal past of every delivered change, readiness for delivery, fork
//! detection, and summaries.
//!
//! The causal past of a change is kept as a **frontier**: per device, the maximal changes of that device in
//! the past (one per device without a fork, so it is the version vector of SY36 with hashes). It is computed
//! exactly from the frontiers of `prev` and of every `deps` entry, so it does not rely on the author having
//! listed every advanced tip. The causal test SY37 (`in_past`) is then "the dot is on the `prev` chain of one
//! of the frontier's changes of its device": an O(1) dseq comparison for a device that never forked, a walk
//! down the `prev` links otherwise.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::change::{Cid, Header};
use super::hlc::DeviceId;

/// Per device, the tips `[dseq, cid]` of a set of chains: a version vector with hashes (§12.4).
pub type Summary = BTreeMap<DeviceId, BTreeSet<(u64, Cid)>>;

pub fn summary_to_json(s: &Summary) -> Value {
    Value::Array(s.iter().flat_map(|(d, tips)| tips.iter().map(move |(n, c)| json!([d.to_string(), n, c.to_string()]))).collect())
}

pub fn summary_from_json(v: &Value) -> Option<Summary> {
    let mut out = Summary::new();
    for e in v.as_array()? {
        let a = e.as_array().filter(|a| a.len() == 3)?;
        out.entry(DeviceId::parse(a[0].as_str()?)?).or_default().insert((a[1].as_u64()?, Cid::parse(a[2].as_str()?)?));
    }
    Some(out)
}

/// Whether a held change can be delivered now (SY2, SY33).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// `prev` or a `deps` entry is not delivered yet.
    Waiting,
    /// `prev` or a dep is delivered but does not match (`dseq != prev.dseq + 1`, another device, or a dep whose
    /// `(device, dseq)` differs from the delivered change with that `cid`). Never delivered.
    Corrupt(String),
}

/// SY37 as a capability: all that `State::apply`, `State::collapse` and `project` need of a causal index. `d` is
/// in the causal past of `w` (`w` itself included); both are delivered.
pub trait Past {
    fn in_past(&self, d: &Cid, w: &Cid) -> bool;
}

impl Past for CausalIndex {
    fn in_past(&self, d: &Cid, w: &Cid) -> bool {
        CausalIndex::in_past(self, d, w)
    }
}

/// The causal past of one delivered change: per device, its maximal changes in that past (several for a forked
/// device).
pub type Frontier = BTreeMap<DeviceId, BTreeSet<Cid>>;

/// The frontier of the change `h` that is being delivered, from the frontiers of its `prev` and of every dep
/// (`frontier_of`; a source without one adds nothing) and the chain test `below(x, y)`: `x` is strictly below `y`
/// on `y`'s `prev` chain. `below` is asked about `h.cid` too, so the log must already hold `h`'s header. This is
/// the one computation behind `CausalIndex::insert` and every other log (`replica::Log::insert`).
pub fn frontier_for<F: Borrow<Frontier>>(h: &Header, frontier_of: impl Fn(&Cid) -> Option<F>, below: impl Fn(&Cid, &Cid) -> bool) -> Frontier {
    let mut cand: Frontier = BTreeMap::new();
    cand.entry(h.device).or_default().insert(h.cid);
    for s in h.prev.into_iter().chain(h.deps.iter().map(|d| d.cid)) {
        if let Some(f) = frontier_of(&s) {
            for (dev, set) in f.borrow() {
                cand.entry(*dev).or_default().extend(set.iter().copied());
            }
        }
    }
    cand.into_iter()
        .map(|(dev, set)| {
            let keep: BTreeSet<Cid> = set.iter().copied().filter(|x| !set.iter().any(|y| y != x && below(x, y))).collect();
            (dev, keep)
        })
        .collect()
}

/// Whether the held change `h` can be delivered now (SY2, SY33), given `(device, dseq)` of the delivered changes
/// (`delivered`). The one rule behind `CausalIndex::readiness` and every other log.
pub fn readiness_of(h: &Header, delivered: impl Fn(&Cid) -> Option<(DeviceId, u64)>) -> Readiness {
    if let Some(p) = h.prev {
        match delivered(&p) {
            None => return Readiness::Waiting,
            Some((device, dseq)) if device != h.device || dseq + 1 != h.dseq => {
                return Readiness::Corrupt(format!("prev {p} is {}#{}, not {}#{}", device, dseq, h.device, h.dseq - 1));
            }
            Some(_) => {}
        }
    } else if h.dseq != 1 {
        return Readiness::Corrupt("no prev but dseq > 1".into());
    }
    let mut waiting = false;
    for d in &h.deps {
        match delivered(&d.cid) {
            None => waiting = true,
            Some((device, dseq)) if device != d.device || dseq != d.dseq => {
                return Readiness::Corrupt(format!("dep {} is {}#{}, not {}#{}", d.cid, device, dseq, d.device, d.dseq));
            }
            Some(_) => {}
        }
    }
    if waiting { Readiness::Waiting } else { Readiness::Ready }
}

/// The delivered set's causal index.
#[derive(Debug, Clone, Default)]
pub struct CausalIndex {
    headers: BTreeMap<Cid, Header>,
    frontier: BTreeMap<Cid, Frontier>,
    by_device: BTreeMap<DeviceId, BTreeMap<u64, BTreeSet<Cid>>>,
    /// Delivered changes that are the `prev` of another delivered change.
    has_child: BTreeSet<Cid>,
    forked: BTreeSet<DeviceId>,
}

impl CausalIndex {
    pub fn contains(&self, cid: &Cid) -> bool {
        self.headers.contains_key(cid)
    }

    pub fn header(&self, cid: &Cid) -> Option<&Header> {
        self.headers.get(cid)
    }

    pub fn len(&self) -> usize {
        self.headers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.headers.is_empty()
    }

    pub fn headers(&self) -> impl Iterator<Item = &Header> {
        self.headers.values()
    }

    pub fn cids(&self) -> impl Iterator<Item = &Cid> {
        self.headers.keys()
    }

    pub fn readiness(&self, h: &Header) -> Readiness {
        readiness_of(h, |c| self.headers.get(c).map(|h| (h.device, h.dseq)))
    }

    /// Adds a delivered change. The caller has checked `readiness == Ready`.
    pub fn insert(&mut self, h: Header) {
        if self.headers.contains_key(&h.cid) {
            return;
        }
        let level = self.by_device.entry(h.device).or_default().entry(h.dseq).or_default();
        level.insert(h.cid);
        if level.len() > 1 {
            self.forked.insert(h.device);
        }
        if let Some(p) = h.prev {
            self.has_child.insert(p);
        }
        let cid = h.cid;
        self.headers.insert(cid, h);
        let reduced = frontier_for(&self.headers[&cid], |s| self.frontier.get(s), |x, y| self.on_chain_below(x, y));
        self.frontier.insert(cid, reduced);
    }

    /// `d` is `t` or on `t`'s `prev` chain (both delivered, `d != t` allowed).
    pub fn on_chain(&self, d: &Cid, t: &Cid) -> bool {
        d == t || self.on_chain_below(d, t)
    }

    fn on_chain_below(&self, d: &Cid, t: &Cid) -> bool {
        let (Some(dh), Some(th)) = (self.headers.get(d), self.headers.get(t)) else { return false };
        if dh.device != th.device || th.dseq <= dh.dseq {
            return false;
        }
        if !self.forked.contains(&dh.device) {
            return true;
        }
        let mut cur = th;
        while cur.dseq > dh.dseq {
            match cur.prev.and_then(|p| self.headers.get(&p)) {
                Some(p) => cur = p,
                None => return false,
            }
        }
        cur.cid == dh.cid
    }

    /// SY37: the delivered change `d` is in the causal past of the delivered change `w` (`w` itself included).
    pub fn in_past(&self, d: &Cid, w: &Cid) -> bool {
        if d == w {
            return true;
        }
        let (Some(dh), Some(f)) = (self.headers.get(d), self.frontier.get(w)) else { return false };
        f.get(&dh.device).is_some_and(|tips| tips.iter().any(|t| self.on_chain(d, t)))
    }

    /// The frontier (per device, maximal changes) of a delivered change's causal past.
    pub fn frontier(&self, w: &Cid) -> Option<&Frontier> {
        self.frontier.get(w)
    }

    /// SY40: devices with two delivered changes at one `dseq`.
    pub fn forked_devices(&self) -> &BTreeSet<DeviceId> {
        &self.forked
    }

    /// The delivered tips: per device, delivered changes that no delivered change has as `prev`.
    pub fn tips(&self) -> Summary {
        let mut out = Summary::new();
        for (dev, levels) in &self.by_device {
            for (n, cids) in levels {
                for c in cids {
                    if !self.has_child.contains(c) {
                        out.entry(*dev).or_default().insert((*n, *c));
                    }
                }
            }
        }
        out
    }

    /// The delivered `dseq` levels of a device (for the gap-free check, P7).
    pub fn levels(&self, dev: &DeviceId) -> Option<&BTreeMap<u64, BTreeSet<Cid>>> {
        self.by_device.get(dev)
    }

    pub fn devices(&self) -> impl Iterator<Item = &DeviceId> {
        self.by_device.keys()
    }
}

/// Every change of `headers` in the `prev`-closure of the tips of `summary` (§12.4: what the summary's owner
/// is known to hold). A tip whose header is unknown covers nothing (its owner is sent everything of that
/// device, and duplicates are dropped by `cid`).
pub fn covered_by(summary: &Summary, header: impl Fn(&Cid) -> Option<(u64, Option<Cid>)>) -> BTreeSet<Cid> {
    let mut out = BTreeSet::new();
    for tips in summary.values() {
        for (_, tip) in tips {
            let mut cur = Some(*tip);
            while let Some(c) = cur {
                let Some((_, prev)) = header(&c) else { break };
                if !out.insert(c) {
                    break;
                }
                cur = prev;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::change::Dep;
    use super::super::hlc::Stamp;
    use super::*;

    fn dev(n: u64) -> DeviceId {
        DeviceId::new(n).unwrap()
    }

    fn hdr(c: u8, d: u64, n: u64, prev: Option<u8>, deps: &[(u8, u64, u64)]) -> Header {
        Header {
            cid: Cid([c; 16]),
            device: dev(d),
            dseq: n,
            prev: prev.map(|p| Cid([p; 16])),
            deps: deps.iter().map(|(dc, dd, dn)| Dep { device: dev(*dd), dseq: *dn, cid: Cid([*dc; 16]) }).collect(),
            hlc: Stamp::new(u64::from(c), 0, dev(d)).unwrap(),
        }
    }

    #[test]
    fn readiness_waits_for_prev_and_deps_and_rejects_mismatches() {
        let mut ix = CausalIndex::default();
        let a1 = hdr(1, 1, 1, None, &[]);
        let b1 = hdr(2, 2, 1, None, &[(1, 1, 1)]);
        assert_eq!(ix.readiness(&b1), Readiness::Waiting);
        assert_eq!(ix.readiness(&a1), Readiness::Ready);
        ix.insert(a1);
        assert_eq!(ix.readiness(&b1), Readiness::Ready);
        let wrong = hdr(3, 2, 1, None, &[(1, 1, 5)]);
        assert!(matches!(ix.readiness(&wrong), Readiness::Corrupt(_)));
        let gap = hdr(4, 1, 3, Some(1), &[]);
        assert!(matches!(ix.readiness(&gap), Readiness::Corrupt(_)), "dseq must be prev.dseq + 1");
        let other = hdr(5, 2, 2, Some(1), &[]);
        assert!(matches!(ix.readiness(&other), Readiness::Corrupt(_)), "prev must be the same device");
    }

    #[test]
    fn causal_past_and_concurrency() {
        // a1 <- a2 ; b1 (concurrent with a1, a2) ; b2 saw a1 (dep) ; c1 saw a2 and b2.
        let mut ix = CausalIndex::default();
        for h in [
            hdr(1, 1, 1, None, &[]),
            hdr(2, 1, 2, Some(1), &[]),
            hdr(3, 2, 1, None, &[]),
            hdr(4, 2, 2, Some(3), &[(1, 1, 1)]),
            hdr(5, 3, 1, None, &[(2, 1, 2), (4, 2, 2)]),
        ] {
            assert_eq!(ix.readiness(&h), Readiness::Ready);
            ix.insert(h);
        }
        let c = |n: u8| Cid([n; 16]);
        assert!(ix.in_past(&c(1), &c(2)));
        assert!(!ix.in_past(&c(2), &c(1)));
        assert!(ix.in_past(&c(1), &c(4)));
        assert!(!ix.in_past(&c(2), &c(4)), "b2 saw a1 only");
        assert!(!ix.in_past(&c(3), &c(2)) && !ix.in_past(&c(2), &c(3)), "concurrent");
        for x in 1..=5 {
            assert!(ix.in_past(&c(x), &c(5)), "c1 saw everything: {x}");
        }
        let tips = ix.tips();
        assert_eq!(tips.values().map(|s| s.len()).sum::<usize>(), 3);
        assert!(ix.forked_devices().is_empty());
    }

    #[test]
    fn forks_keep_both_branches_apart() {
        // Device 1 restored after a1: a2 and a2' both extend a1. Device 2 saw a2' only.
        let mut ix = CausalIndex::default();
        for h in [hdr(1, 1, 1, None, &[]), hdr(2, 1, 2, Some(1), &[]), hdr(12, 1, 2, Some(1), &[]), hdr(3, 2, 1, None, &[(12, 1, 2)])] {
            ix.insert(h);
        }
        let c = |n: u8| Cid([n; 16]);
        assert_eq!(ix.forked_devices().iter().copied().collect::<Vec<_>>(), [dev(1)]);
        assert!(ix.in_past(&c(12), &c(3)));
        assert!(!ix.in_past(&c(2), &c(3)), "same device and dseq, other branch");
        assert!(ix.in_past(&c(1), &c(3)));
        // A rotation hello that covers both branches.
        ix.insert(hdr(4, 9, 1, None, &[(2, 1, 2), (3, 2, 1)]));
        assert!(ix.in_past(&c(2), &c(4)) && ix.in_past(&c(12), &c(4)));
        assert_eq!(ix.frontier(&c(4)).unwrap()[&dev(1)].len(), 2, "two maximal changes of the forked device");
        assert_eq!(ix.tips()[&dev(1)].len(), 2, "both branches are tips of device 1 (deps are not prev links)");
    }

    #[test]
    fn covered_by_walks_prev_chains() {
        let hs: BTreeMap<Cid, Header> =
            [hdr(1, 1, 1, None, &[]), hdr(2, 1, 2, Some(1), &[]), hdr(3, 1, 3, Some(2), &[])].into_iter().map(|h| (h.cid, h)).collect();
        let look = |c: &Cid| hs.get(c).map(|h| (h.dseq, h.prev));
        let mut s = Summary::new();
        s.entry(dev(1)).or_default().insert((2, Cid([2; 16])));
        assert_eq!(covered_by(&s, look).len(), 2);
        let mut unknown = Summary::new();
        unknown.entry(dev(1)).or_default().insert((7, Cid([9; 16])));
        assert!(covered_by(&unknown, look).is_empty(), "an unknown tip covers nothing");
        assert_eq!(summary_from_json(&summary_to_json(&s)).unwrap(), s);
    }
}
