//! Compaction in pages (`docs/spec.md` §12.8): the two scans of a
//! compaction, GC-1's cuts and the prunable held bodies, in bounded pages with a cursor, in the order every backend
//! takes them in. The whole answers stay `Replica::checkpoint_cuts` and `Replica::prunable`; these are the oracle's
//! pages, and the property tests require that the pages of either, run to the end, give exactly the whole answer.
//!
//! - Cuts: the candidate rows are the rows with a text field of two or more versions (a store over
//!   tables keeps that count per row), in entity-key order `(t, id)`. A page reads at most `limit` (at least 1) candidates after the cursor,
//!   lineage rows included (they are read and give no cut). A row's cuts depend only on the state, never on the
//!   other rows of the page, so the pages partition the whole answer.
//! - Bodies: the prunable changes in log-key order `(device, dseq, cid)`, at most `limit` after the cursor. Whether a
//!   body may go never depends on another body being held, so pruning a page does not change the next one.

use std::collections::BTreeSet;
use std::ops::Bound;

use super::change::{Cid, Cut};
use super::hlc::Stamp;
use super::schema::{Kind, Schema};
use super::replica::{LogKey, Replica, register_cut, text_refs};
use super::state::EntityKey;

/// One page of GC-1's cuts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutsPage<S: Schema> {
    /// The cuts of the page's rows, sorted.
    pub cuts: Vec<Cut<S>>,
    /// How many versions they make absent.
    pub absent: usize,
    /// Candidate rows read (at most the limit).
    pub rows: usize,
    /// The last row read when more candidates follow; `None` when the scan reached the end.
    pub next: Option<EntityKey<S>>,
}

impl<S: Schema> Default for CutsPage<S> {
    fn default() -> Self {
        CutsPage { cuts: Vec::new(), absent: 0, rows: 0, next: None }
    }
}

/// One page of the prunable held bodies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrunablePage {
    /// In log-key order.
    pub cids: Vec<Cid>,
    /// The last key of the page when more prunable bodies follow; `None` at the end.
    pub next: Option<LogKey>,
}

/// Whether a row is a candidate of a checkpoint: a text field with two or more versions.
pub fn is_cut_candidate(row: &super::state::Row) -> bool {
    row.text.values().any(|vs| vs.len() >= 2)
}

impl<S: Schema> Replica<S> {
    /// `checkpoint_cuts` for at most `limit` candidate rows after `after` (module comment). With no stability (this
    /// device is not a member) the scan ends at once with nothing.
    pub fn checkpoint_cuts_page(&self, after: Option<&EntityKey<S>>, limit: usize) -> CutsPage<S> {
        let limit = limit.max(1);
        let mut page = CutsPage::default();
        let Some(judge) = Judge::of(self) else { return page };
        let from = after.map_or(Bound::Unbounded, |k| Bound::Excluded(k.clone()));
        let mut last: Option<&EntityKey<S>> = None;
        for (key, row) in self.state().rows.range((from, Bound::Unbounded)).filter(|(_, row)| is_cut_candidate(row)) {
            if page.rows >= limit {
                page.next = last.cloned();
                break;
            }
            page.rows += 1;
            last = Some(key);
            judge.row(key, row, &mut page);
        }
        page.cuts.sort();
        page
    }

    /// The cuts of exactly these rows, judged as the scan judges them on the state as it is now (`rows` = the
    /// candidates among them). A pass that the replica moved under computes a chunk's cuts again with it before it
    /// writes them (`gc_pass`).
    pub fn checkpoint_cuts_of(&self, keys: &[EntityKey<S>]) -> CutsPage<S> {
        let mut page = CutsPage::default();
        let Some(judge) = Judge::of(self) else { return page };
        let keys: BTreeSet<&EntityKey<S>> = keys.iter().collect();
        for key in keys {
            if let Some(row) = self.state().rows.get(key).filter(|row| is_cut_candidate(row)) {
                page.rows += 1;
                judge.row(key, row, &mut page);
            }
        }
        page.cuts.sort();
        page
    }

    /// `prunable` in log-key order, at most `limit` after `after` (module comment).
    pub fn prunable_page(&self, relay_has: Option<&BTreeSet<Cid>>, pt: u64, keep_ms: u64, after: Option<&LogKey>, limit: usize) -> PrunablePage {
        let limit = limit.max(1);
        let mut keys: Vec<LogKey> = self
            .prunable(relay_has, pt, keep_ms)
            .into_iter()
            .filter_map(|c| self.held().get(&c).map(|e| (e.device, e.dseq, c)))
            .filter(|k| after.is_none_or(|a| k > a))
            .collect();
        keys.sort();
        let next = (keys.len() > limit).then(|| keys[limit - 1]);
        keys.truncate(limit);
        PrunablePage { cids: keys.into_iter().map(|k| k.2).collect(), next }
    }
}

/// GC-1 as `checkpoint_cuts` judges a row: the skip set and the cross-row references built over the whole state,
/// stability from the replica.
struct Judge<'a, S: Schema> {
    stable: super::replica::Stability<'a>,
    skip: BTreeSet<EntityKey<S>>,
    refs: BTreeSet<(String, Stamp)>,
}

impl<'a, S: Schema> Judge<'a, S> {
    fn of(r: &'a Replica<S>) -> Option<Judge<'a, S>> {
        let stable = r.stability()?;
        let st = r.state();
        let mut skip: BTreeSet<EntityKey<S>> = st.tombstones.keys().cloned().collect();
        for ts in st.tombstones.values() {
            skip.extend(ts.iter().filter_map(|t| t.successor.clone()));
        }
        for (key, row) in &st.rows {
            S::pin(key, row, &mut skip);
        }
        Some(Judge { stable, skip, refs: text_refs(st) })
    }

    fn row(&self, key: &EntityKey<S>, row: &super::state::Row, page: &mut CutsPage<S>) {
        if self.skip.contains(key) {
            return;
        }
        for (f, vs) in &row.text {
            if let Some((stamp, below)) = register_cut(vs, &|c| self.stable.covers(c), &|s| self.refs.contains(&(f.clone(), s))) {
                page.cuts.push(Cut { t: key.0, id: key.1.clone(), field: <S::Text>::parse(f).expect("a text field"), stamp });
                page.absent += below;
            }
        }
    }
}
