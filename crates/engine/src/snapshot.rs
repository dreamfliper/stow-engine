//! Snapshots (`docs/spec.md` §12.7, §3.4): a replica's delivered state plus the causal headers of
//! the changes it covers. Joining a snapshot gives the state of the union of the two delivered sets: register
//! heads join as `DotFun`, every other part is a union (`State::join`), so the join is commutative,
//! associative and idempotent (P4).
//!
//! Deviation from §12.7's "state plus chains' vv": the snapshot carries the header (`cid`, device, `dseq`,
//! `prev`, `deps`, stamp) of every covered change, not only the chains' version vectors. A replica that joined
//! a snapshot must still answer the causal test of SY37 for any dot a later change's write could replace, and
//! must check `prev` / `deps` of later changes; the headers give both exactly, including across forks. The
//! bodies are not carried (the state already has their effect).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::{Value, json};

use super::causal::{CausalIndex, Readiness, Summary, summary_to_json};
use super::change::{Cid, Header};
use super::schema::Schema;
use super::state::State;

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot<S: Schema> {
    pub headers: Vec<Header>,
    pub state: State<S>,
}

impl<S: Schema> Snapshot<S> {
    /// The delivered summary the snapshot covers.
    pub fn covers(&self) -> Summary {
        self.index().map(|ix| ix.tips()).unwrap_or_default()
    }

    pub fn cids(&self) -> BTreeSet<Cid> {
        self.headers.iter().map(|h| h.cid).collect()
    }

    /// The causal index of the covered changes; `None` when the headers are not causally closed.
    pub fn index(&self) -> Option<CausalIndex> {
        let mut ix = CausalIndex::default();
        insert_closed(&mut ix, &self.headers).then_some(ix)
    }

    pub fn to_json(&self) -> Value {
        let mut headers = self.headers.clone();
        headers.sort_by(|a, b| (a.device, a.dseq, a.cid).cmp(&(b.device, b.dseq, b.cid)));
        json!({
            "covers": summary_to_json(&self.covers()),
            "headers": headers.iter().map(Header::to_json).collect::<Vec<_>>(),
            "state": self.state.to_json(),
        })
    }

    pub fn from_json(v: &Value) -> Option<Snapshot<S>> {
        let headers = v.get("headers")?.as_array()?.iter().map(Header::from_json).collect::<Option<Vec<_>>>()?;
        Some(Snapshot { headers, state: State::from_json(v.get("state")?)? })
    }
}

/// The headers of `headers` that `known` does not hold yet, each once, in a causal order: every header after its
/// `prev` and its deps (Kahn's algorithm over those links; ties in `(device, dseq, cid)` order, so the order is a
/// function of the set). `None` when the set is not causally closed over `known`: a `prev` or a dep that is
/// neither known nor among the headers, or a cycle. Linear in headers and links after one sort. Also `None` when
/// one `cid` comes with two different headers (no change set has that; `insert_closed_order` then takes the sweeps).
///
/// Only the links are looked at. Whether a `prev` or a dep matches the change it names (SY33: its device and
/// `dseq`) is not checked here: the caller checks `readiness` for each header as it inserts it in this order, as
/// `insert_closed_order` does.
pub fn closed_order<'a>(headers: &'a [Header], known: &dyn Fn(&Cid) -> bool) -> Option<Vec<&'a Header>> {
    let mut rest: Vec<&Header> = headers.iter().filter(|h| !known(&h.cid)).collect();
    rest.sort_by(|a, b| (a.device, a.dseq, a.cid).cmp(&(b.device, b.dseq, b.cid)));
    rest.dedup();
    let at: BTreeMap<Cid, usize> = rest.iter().enumerate().map(|(i, h)| (h.cid, i)).collect();
    if at.len() != rest.len() {
        return None;
    }
    // Per header, how many of its sources are still to come; per source, the headers waiting for it.
    let mut waiting = vec![0usize; rest.len()];
    let mut waiters: Vec<Vec<usize>> = vec![Vec::new(); rest.len()];
    for (i, h) in rest.iter().enumerate() {
        let sources: BTreeSet<Cid> = h.prev.into_iter().chain(h.deps.iter().map(|d| d.cid)).collect();
        for s in sources {
            match at.get(&s) {
                Some(&j) => {
                    waiting[i] += 1;
                    waiters[j].push(i);
                }
                None if known(&s) => {}
                None => return None,
            }
        }
    }
    let mut ready: VecDeque<usize> = (0..rest.len()).filter(|&i| waiting[i] == 0).collect();
    let mut order = Vec::with_capacity(rest.len());
    while let Some(i) = ready.pop_front() {
        order.push(rest[i]);
        for &w in &waiters[i] {
            waiting[w] -= 1;
            if waiting[w] == 0 {
                ready.push_back(w);
            }
        }
    }
    (order.len() == rest.len()).then_some(order)
}

/// Inserts `headers` into `ix` in a causal order. `false` (and `ix` partly extended) when some header's `prev`
/// or deps are neither in `ix` nor in `headers`, or do not match.
pub fn insert_closed(ix: &mut CausalIndex, headers: &[Header]) -> bool {
    insert_closed_order(ix, headers).is_some()
}

/// `insert_closed`, returning the changes it inserted in the order it used (a linear extension of the causal
/// order): a store that records a delivery order for headers that come without one (a format-2 file, a snapshot)
/// uses this one. `None` (and `ix` partly extended) where `insert_closed` is false.
pub fn insert_closed_order(ix: &mut CausalIndex, headers: &[Header]) -> Option<Vec<Cid>> {
    let mut by_cid: BTreeMap<Cid, &Header> = BTreeMap::new();
    if headers.iter().any(|h| by_cid.insert(h.cid, h).is_some_and(|other| other != h)) {
        // One `cid` under two different headers: which of them counts depended on the sweeps' order. No honest
        // input has this (the `cid` is a hash over the header's fields), so it keeps the sweeps and their answer.
        let before: BTreeSet<Cid> = ix.cids().copied().collect();
        return insert_closed_by_sweeps(ix, headers).then(|| ix.cids().filter(|c| !before.contains(c)).copied().collect());
    }
    let order = closed_order(headers, &|c| ix.contains(c))?;
    let mut out = Vec::with_capacity(order.len());
    for h in order {
        // Every source is in `ix` by now, so this is `Ready` or a mismatch (SY33).
        if ix.readiness(h) != Readiness::Ready {
            return None;
        }
        ix.insert(h.clone());
        out.push(h.cid);
    }
    Some(out)
}

/// `insert_closed` as it was before it became linear: sweeps in `(device, dseq, cid)` order until nothing waits,
/// quadratic for interleaved devices. Kept for the one input above and as the reference of the tests.
fn insert_closed_by_sweeps(ix: &mut CausalIndex, headers: &[Header]) -> bool {
    let mut rest: Vec<&Header> = headers.iter().filter(|h| !ix.contains(&h.cid)).collect();
    rest.sort_by(|a, b| (a.device, a.dseq, a.cid).cmp(&(b.device, b.dseq, b.cid)));
    while !rest.is_empty() {
        let before = rest.len();
        let mut next = Vec::new();
        for h in rest {
            if ix.contains(&h.cid) {
                continue;
            }
            match ix.readiness(h) {
                Readiness::Ready => ix.insert(h.clone()),
                Readiness::Waiting => next.push(h),
                Readiness::Corrupt(_) => return false,
            }
        }
        if next.len() == before {
            return false;
        }
        rest = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::change::Dep;
    use super::super::hlc::{DeviceId, Stamp};
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, n: u64) -> u64 {
            // splitmix64
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % n
        }
    }

    fn cid(n: u32) -> Cid {
        let mut b = [0u8; 16];
        // Not in creation order, so `cid` order and causal order disagree.
        b[..4].copy_from_slice(&(n.wrapping_mul(2_654_435_761)).to_be_bytes());
        b[12..].copy_from_slice(&n.to_be_bytes());
        Cid(b)
    }

    /// A causally closed history of `n` changes on `devices` interleaved devices, some of them forked (a second
    /// change on a `prev` that already has a child), with deps on the other devices' current tips.
    fn history(rng: &mut Rng, devices: u64, n: u32, forks: bool) -> Vec<Header> {
        let mut out: Vec<Header> = Vec::new();
        let mut chains: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for i in 0..n {
            // Device ids on both sides of 2^63, so their order is the unsigned one.
            let d = rng.next(devices);
            let device = DeviceId::new(if d % 2 == 0 { d + 1 } else { (1 << 63) + d }).unwrap();
            let chain: Vec<usize> = chains.get(&d).cloned().unwrap_or_default();
            let prev = match chain.len() {
                0 => None,
                len if forks && rng.next(12) == 0 => Some(chain[rng.next(len as u64) as usize]),
                len => Some(chain[len - 1]),
            };
            let mut deps = Vec::new();
            for (other, c) in &chains {
                if *other != d && rng.next(3) == 0 && !c.is_empty() {
                    let h = &out[c[rng.next(c.len() as u64) as usize]];
                    deps.push(Dep { device: h.device, dseq: h.dseq, cid: h.cid });
                }
            }
            let h = Header {
                cid: cid(i + 1),
                device,
                dseq: prev.map_or(1, |p| out[p].dseq + 1),
                prev: prev.map(|p| out[p].cid),
                deps,
                hlc: Stamp::new(u64::from(i) + 1, 0, device).unwrap(),
            };
            chains.entry(d).or_default().push(out.len());
            out.push(h);
        }
        out
    }

    fn shuffled(rng: &mut Rng, mut v: Vec<Header>) -> Vec<Header> {
        for i in (1..v.len()).rev() {
            v.swap(i, rng.next(i as u64 + 1) as usize);
        }
        v
    }

    fn same_index(a: &CausalIndex, b: &CausalIndex, ctx: &str) {
        assert_eq!(a.cids().collect::<Vec<_>>(), b.cids().collect::<Vec<_>>(), "{ctx}: delivered set");
        assert_eq!(a.tips(), b.tips(), "{ctx}: tips");
        assert_eq!(a.forked_devices(), b.forked_devices(), "{ctx}: forked devices");
        for c in a.cids() {
            assert_eq!(a.frontier(c), b.frontier(c), "{ctx}: frontier of {c}");
            assert_eq!(a.header(c), b.header(c), "{ctx}: header of {c}");
        }
        for d in a.devices() {
            assert_eq!(a.levels(d), b.levels(d), "{ctx}: levels of {d}");
        }
    }

    #[test]
    fn the_linear_insert_closed_builds_the_index_the_sweeps_built() {
        for seed in 0..120u64 {
            let mut rng = Rng(seed);
            let n = 20 + rng.next(180) as u32;
            let hs = history(&mut rng, 2 + seed % 5, n, seed % 3 != 0);
            let given = shuffled(&mut rng, hs.clone());
            // Into an empty index, and on top of a causally closed prefix (a join, a restore of a grown file).
            for prefix in [0, hs.len() / 3] {
                let (mut a, mut b) = (CausalIndex::default(), CausalIndex::default());
                assert!(insert_closed_by_sweeps(&mut a, &hs[..prefix]) && insert_closed(&mut b, &hs[..prefix]));
                let ctx = format!("seed {seed} prefix {prefix}");
                assert!(insert_closed_by_sweeps(&mut a, &given), "{ctx}: the reference takes a closed history");
                let order = insert_closed_order(&mut b, &given).unwrap_or_else(|| panic!("{ctx}: refused a closed history"));
                same_index(&a, &b, &ctx);
                // The order is a linear extension of the causal order, holds each new change once, and is a
                // function of the set (not of the order the headers were given in).
                assert_eq!(order.len(), hs.len() - prefix, "{ctx}");
                let pos: BTreeMap<Cid, usize> = order.iter().enumerate().map(|(i, c)| (*c, i)).collect();
                for h in &hs[prefix..] {
                    for s in h.prev.into_iter().chain(h.deps.iter().map(|d| d.cid)) {
                        assert!(pos.get(&s).is_none_or(|p| *p < pos[&h.cid]), "{ctx}: {} before its source {s}", h.cid);
                    }
                }
                let mut c = CausalIndex::default();
                assert!(insert_closed(&mut c, &hs[..prefix]));
                let mut twice = shuffled(&mut rng, hs.clone());
                twice.extend(hs.iter().take(5).cloned());
                assert_eq!(insert_closed_order(&mut c, &twice).as_deref(), Some(&order[..]), "{ctx}: order of the set");
            }
        }
    }

    #[test]
    fn the_linear_insert_closed_refuses_what_the_sweeps_refused() {
        let mut outcomes: BTreeMap<&str, BTreeSet<bool>> = BTreeMap::new();
        for seed in 0..120u64 {
            let mut rng = Rng(1000 + seed);
            let n = 10 + rng.next(60) as u32;
            let mut hs = history(&mut rng, 2 + seed % 4, n, seed % 2 == 0);
            let victim = rng.next(hs.len() as u64) as usize;
            let other = rng.next(hs.len() as u64) as usize;
            let what = match seed % 6 {
                // A hole: one header is not there (closed again only when nothing named it).
                0 => {
                    hs.remove(victim);
                    "a missing header"
                }
                // A `dseq` that does not follow `prev`.
                1 => {
                    hs[victim].dseq += 1;
                    "a wrong dseq"
                }
                // A dep whose `(device, dseq)` is not the named change's.
                2 => {
                    let d = Dep { device: hs[other].device, dseq: hs[other].dseq + 7, cid: hs[other].cid };
                    hs[victim].deps.push(d);
                    "a dep that does not match"
                }
                // A dep on a change nobody has.
                3 => {
                    let d = Dep { device: hs[other].device, dseq: 1, cid: cid(900_000) };
                    hs[victim].deps.push(d);
                    "an unknown dep"
                }
                // A change that depends on itself, or on a later one (a cycle when that one depends on it).
                4 => {
                    let d = Dep { device: hs[victim].device, dseq: hs[victim].dseq, cid: hs[victim].cid };
                    hs[victim].deps.push(d);
                    "a self dep"
                }
                _ => {
                    let (lo, hi) = (victim.min(other), victim.max(other));
                    let d = Dep { device: hs[hi].device, dseq: hs[hi].dseq, cid: hs[hi].cid };
                    hs[lo].deps.push(d);
                    "a dep on a later change"
                }
            };
            let given = shuffled(&mut rng, hs);
            let (mut a, mut b) = (CausalIndex::default(), CausalIndex::default());
            let reference = insert_closed_by_sweeps(&mut a, &given);
            assert_eq!(insert_closed(&mut b, &given), reference, "seed {seed}: {what}");
            if reference {
                same_index(&a, &b, &format!("seed {seed}: {what}"));
            }
            // `closed_order` by itself refuses exactly the sets that are not closed (a source nobody has, a cycle).
            // It does not compare a `dseq` or a dep with the change it names: it orders such a set, and the insert
            // refuses it by `readiness`.
            let ordered = closed_order(&given, &|_| false).is_some();
            assert!(ordered || !reference, "seed {seed}: {what}: the order refused a set the sweeps took");
            match what {
                "a wrong dseq" => assert!(ordered, "seed {seed}: {what}: the links are closed"),
                "a dep that does not match" => {}
                _ => assert_eq!(ordered, reference, "seed {seed}: {what}: closed or not"),
            }
            outcomes.entry(what).or_default().insert(reference);
        }
        // Each kind of damage was refused at least once. Two kinds can leave a closed set: a hole that nothing
        // named, and a dep on a later change that does not depend on this one (no cycle, one more dep).
        for (what, seen) in outcomes {
            assert!(seen.contains(&false), "{what} was never refused");
            assert!(matches!(what, "a missing header" | "a dep on a later change") || !seen.contains(&true), "{what} was accepted");
        }
    }

    #[test]
    fn a_long_interleaved_history_is_inserted_in_one_pass() {
        // 30,000 headers of 3 interleaved devices took the sweeps about 20 s; unoptimised and
        // on a busy machine this takes a second or two.
        let mut rng = Rng(7);
        let hs = history(&mut rng, 3, 30_000, false);
        let given = shuffled(&mut rng, hs.clone());
        let mut ix = CausalIndex::default();
        let started = std::time::Instant::now();
        assert_eq!(insert_closed_order(&mut ix, &given).map(|o| o.len()), Some(hs.len()));
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "took {:?}", started.elapsed());
        assert_eq!(ix.len(), hs.len());
    }
}
