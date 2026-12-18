//! The text version graph (`docs/spec.md` §7.3-§7.4, TX1-TX7, SP2-SP5): ancestry, heads, maximal
//! common ancestors, the merge base, the n-way merge in a fixed fold order, and the ranking that splits heads
//! into a winner group and losing branches.
//!
//! The graph is built by the caller with parent links already resolved (TX1's lineage rule lives in
//! `project.rs`). Nodes are compared by `(stamp, text, node index)`; callers build nodes in a canonical order so
//! the index is the same on every replica, which only matters for versions that share stamp and text (forks).

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use super::diff3::{self, Merge};
use super::hlc::Stamp;
use super::schema::TextMerge;

/// A set of graph nodes: a bitset over the word range it touches (`off` = index of its first word), so the
/// ancestry of a version costs space for its own lineage's index range, not for the whole graph (the graph
/// of a 10 000-task file has 20 000 nodes, most of them single-version chains).
#[derive(Debug, Clone, Default)]
pub struct NodeSet {
    off: usize,
    words: Vec<u64>,
}

impl PartialEq for NodeSet {
    fn eq(&self, o: &NodeSet) -> bool {
        self.iter().eq(o.iter())
    }
}

impl Eq for NodeSet {}

impl NodeSet {
    /// An empty set (the length is only a hint, kept for the callers of the dense version).
    pub fn with_len(_n: usize) -> NodeSet {
        NodeSet::default()
    }

    fn word(&self, w: usize) -> u64 {
        if w < self.off { 0 } else { self.words.get(w - self.off).copied().unwrap_or(0) }
    }

    /// Makes word `w` addressable.
    fn reach(&mut self, w: usize) {
        if self.words.is_empty() {
            self.off = w;
            self.words.push(0);
        } else if w < self.off {
            let extra = self.off - w;
            let mut v = vec![0; extra];
            v.extend_from_slice(&self.words);
            self.words = v;
            self.off = w;
        } else if w >= self.off + self.words.len() {
            self.words.resize(w - self.off + 1, 0);
        }
    }

    pub fn insert(&mut self, i: usize) {
        self.reach(i / 64);
        let off = self.off;
        self.words[i / 64 - off] |= 1 << (i % 64);
    }

    pub fn contains(&self, i: usize) -> bool {
        self.word(i / 64) & (1 << (i % 64)) != 0
    }

    pub fn union_with(&mut self, o: &NodeSet) {
        if o.words.is_empty() {
            return;
        }
        self.reach(o.off);
        self.reach(o.off + o.words.len() - 1);
        let off = self.off;
        for (k, b) in o.words.iter().enumerate() {
            self.words[o.off + k - off] |= b;
        }
    }

    pub fn intersect(&self, o: &NodeSet) -> NodeSet {
        let lo = self.off.max(o.off);
        let hi = (self.off + self.words.len()).min(o.off + o.words.len());
        if lo >= hi {
            return NodeSet::default();
        }
        NodeSet { off: lo, words: (lo..hi).map(|w| self.word(w) & o.word(w)).collect() }
    }

    pub fn minus(&self, o: &NodeSet) -> NodeSet {
        NodeSet { off: self.off, words: self.words.iter().enumerate().map(|(k, a)| a & !o.word(self.off + k)).collect() }
    }

    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        let off = self.off;
        self.words.iter().enumerate().flat_map(move |(k, bits)| {
            let bits = *bits;
            (0..64).filter(move |b| bits & (1 << b) != 0).map(move |b| (off + k) * 64 + b)
        })
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0)
    }

    pub fn from_iter(items: impl IntoIterator<Item = usize>) -> NodeSet {
        let mut s = NodeSet::default();
        for i in items {
            s.insert(i);
        }
        s
    }
}

/// One version as a graph node.
#[derive(Debug, Clone)]
pub struct Node {
    pub stamp: Stamp,
    pub text: String,
    pub parents: Vec<usize>,
}

/// A version graph with every node's `anc*` (itself and everything reachable through parents).
#[derive(Debug, Clone)]
pub struct Graph {
    nodes: Vec<Node>,
    anc: Vec<NodeSet>,
}

impl Graph {
    /// Builds the graph. A parent link that would close a cycle (only possible in malformed data) is ignored,
    /// deterministically by node order.
    pub fn new(nodes: Vec<Node>) -> Graph {
        let n = nodes.len();
        let mut anc: Vec<Option<NodeSet>> = vec![None; n];
        let mut state = vec![0u8; n]; // 0 new, 1 on stack, 2 done
        for start in 0..n {
            if state[start] != 0 {
                continue;
            }
            // Iterative post-order DFS.
            let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
            state[start] = 1;
            while let Some(top) = stack.last_mut() {
                let v = top.0;
                if top.1 < nodes[v].parents.len() {
                    let p = nodes[v].parents[top.1];
                    top.1 += 1;
                    if p < n && state[p] == 0 {
                        state[p] = 1;
                        stack.push((p, 0));
                    }
                } else {
                    let mut set = NodeSet::with_len(n);
                    set.insert(v);
                    for &p in &nodes[v].parents {
                        if p < n
                            && state[p] == 2
                            && let Some(a) = &anc[p]
                        {
                            set.union_with(a);
                        }
                    }
                    anc[v] = Some(set);
                    state[v] = 2;
                    stack.pop();
                }
            }
        }
        Graph { nodes, anc: anc.into_iter().map(|a| a.unwrap_or_default()).collect() }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn node(&self, i: usize) -> &Node {
        &self.nodes[i]
    }

    pub fn anc(&self, i: usize) -> &NodeSet {
        &self.anc[i]
    }

    pub fn anc_of(&self, xs: impl IntoIterator<Item = usize>) -> NodeSet {
        let mut s = NodeSet::with_len(self.nodes.len());
        for x in xs {
            s.union_with(&self.anc[x]);
        }
        s
    }

    /// The fold and ranking order of nodes: stamp, then text bytes, then node index.
    pub fn cmp_nodes(&self, a: usize, b: usize) -> Ordering {
        let (x, y) = (&self.nodes[a], &self.nodes[b]);
        x.stamp.cmp(&y.stamp).then_with(|| x.text.as_bytes().cmp(y.text.as_bytes())).then_with(|| a.cmp(&b))
    }

    fn sorted(&self, mut xs: Vec<usize>) -> Vec<usize> {
        xs.sort_by(|a, b| self.cmp_nodes(*a, *b));
        xs.dedup();
        xs
    }

    /// TX2: the elements of `xs` that are not a strict ancestor of another element of `xs`, in node order.
    pub fn heads(&self, xs: impl IntoIterator<Item = usize>) -> Vec<usize> {
        let xs: Vec<usize> = self.sorted(xs.into_iter().collect());
        let set = NodeSet::from_iter(xs.iter().copied());
        let out: Vec<usize> = xs.iter().copied().filter(|&x| !set.iter().any(|y| y != x && self.anc[y].contains(x))).collect();
        out
    }

    /// The minimal elements of a set: those with no strict ancestor in it.
    pub fn minimal(&self, set: &NodeSet) -> Vec<usize> {
        let out: Vec<usize> = set.iter().filter(|&x| self.anc[x].intersect(set).iter().all(|y| y == x)).collect();
        self.sorted(out)
    }

    /// TX3: `heads(anc*(X) ∩ anc*(Y))`.
    pub fn mca(&self, x: &[usize], y: &[usize]) -> Vec<usize> {
        let common = self.anc_of(x.iter().copied()).intersect(&self.anc_of(y.iter().copied()));
        self.heads(common.iter())
    }

    /// The greatest node of a non-empty set in `cmp_nodes` order.
    pub fn greatest(&self, xs: &[usize]) -> Option<usize> {
        xs.iter().copied().max_by(|a, b| self.cmp_nodes(*a, *b))
    }

    pub fn least(&self, xs: &[usize]) -> Option<usize> {
        xs.iter().copied().min_by(|a, b| self.cmp_nodes(*a, *b))
    }
}

/// The result of SP2-SP5 on a head set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// The heads in rank order `h1, h2, ...` (SP2).
    pub order: Vec<usize>,
    /// The winner group `G` in node order (SP3).
    pub winners: Vec<usize>,
    /// `merged(G)`.
    pub shown: String,
    /// The losing branches, ordered by the rank of their best head (SP5).
    pub branches: Vec<Branch>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// `root(h)`: the smallest minimal element of `anc*(h) \ anc*(G)`, shared by the branch's heads.
    pub root: usize,
    /// The losing heads of the branch, in node order.
    pub heads: Vec<usize>,
    /// `B = ∪ (anc*(h) \ anc*(G))`.
    pub versions: NodeSet,
}

/// Merging and ranking over one graph for one field, with memoised `merged` results.
pub struct Merger<'g> {
    pub graph: &'g Graph,
    pub merge: TextMerge,
    memo: RefCell<HashMap<Vec<usize>, Option<String>>>,
}

impl<'g> Merger<'g> {
    pub fn new(graph: &'g Graph, merge: impl Into<TextMerge>) -> Merger<'g> {
        Merger { graph, merge: merge.into(), memo: RefCell::new(HashMap::new()) }
    }

    /// TX4: the merge base of two antichains.
    pub fn base(&self, x: &[usize], y: &[usize]) -> String {
        let m = self.graph.mca(x, y);
        if m.is_empty() {
            return String::new();
        }
        match self.merged(&m) {
            Some(t) => t,
            None => self.graph.node(self.graph.greatest(&m).expect("non-empty")).text.clone(),
        }
    }

    /// TX5 / TX6: the merged text of an antichain, `None` on a conflict. The fold order is `cmp_nodes`.
    pub fn merged(&self, s: &[usize]) -> Option<String> {
        let s = self.graph.sorted(s.to_vec());
        if s.is_empty() {
            return Some(String::new());
        }
        if s.len() == 1 {
            return Some(self.graph.node(s[0]).text.clone());
        }
        if let Some(r) = self.memo.borrow().get(&s) {
            return r.clone();
        }
        let mut acc = vec![s[0]];
        let mut t = self.graph.node(s[0]).text.clone();
        let mut result = Some(());
        for &si in &s[1..] {
            let other = &self.graph.node(si).text;
            let r = match self.merge {
                TextMerge::Equal => {
                    if *other == t {
                        Merge::Clean(t.clone())
                    } else {
                        Merge::Conflict(Vec::new())
                    }
                }
                TextMerge::Diff3 => diff3::merge(&self.base(&acc, &[si]), &t, other),
            };
            match r {
                Merge::Clean(m) => {
                    t = m;
                    acc.push(si);
                }
                Merge::Conflict(_) => {
                    result = None;
                    break;
                }
            }
        }
        let out = result.map(|_| t);
        self.memo.borrow_mut().insert(s, out.clone());
        out
    }

    /// SP2: the rank order of a head set.
    pub fn rank(&self, heads: &[usize]) -> Vec<usize> {
        let g = self.graph;
        let heads = g.sorted(heads.to_vec());
        if heads.len() <= 1 {
            return heads;
        }
        let mut common = g.anc(heads[0]).clone();
        for &h in &heads[1..] {
            common = common.intersect(g.anc(h));
        }
        let o_star = g.heads(common.iter());
        let above = g.anc_of(o_star.iter().copied());
        // Group the heads by side root.
        let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &h in &heads {
            let side = g.anc(h).minus(&above);
            let sigma = g.least(&g.minimal(&side)).expect("a head is never below the common point of an antichain");
            groups.entry(sigma).or_default().push(h);
        }
        let mut roots: Vec<usize> = groups.keys().copied().collect();
        roots.sort_by(|a, b| g.cmp_nodes(*b, *a));
        let mut out = Vec::with_capacity(heads.len());
        for r in roots {
            let members = &groups[&r];
            if members.len() == 1 {
                out.push(members[0]);
            } else {
                out.extend(self.rank(members));
            }
        }
        out
    }

    /// SP2-SP5 on a head set (an antichain of at least one node).
    pub fn partition(&self, heads: &[usize]) -> Partition {
        let g = self.graph;
        let order = self.rank(heads);
        let mut winners = vec![order[0]];
        let mut losers = Vec::new();
        let mut shown = g.node(order[0]).text.clone();
        for &h in &order[1..] {
            let mut cand = winners.clone();
            cand.push(h);
            match self.merged(&cand) {
                Some(t) => {
                    winners = cand;
                    shown = t;
                }
                None => losers.push(h),
            }
        }
        let winners = g.sorted(winners);
        let won = g.anc_of(winners.iter().copied());
        let mut branches: Vec<Branch> = Vec::new();
        for h in losers {
            let side = g.anc(h).minus(&won);
            let root = g.least(&g.minimal(&side)).expect("a losing head is not below the winners");
            match branches.iter_mut().find(|b| b.root == root) {
                Some(b) => {
                    b.heads.push(h);
                    b.versions.union_with(&side);
                }
                None => branches.push(Branch { root, heads: vec![h], versions: side }),
            }
        }
        for b in &mut branches {
            b.heads = g.sorted(std::mem::take(&mut b.heads));
        }
        Partition { order, winners, shown, branches }
    }
}

#[cfg(test)]
mod tests {
    use super::super::hlc::DeviceId;
    use super::*;
    use crate::testkit::TextField;

    fn st(l: u64) -> Stamp {
        Stamp::new(l, 0, DeviceId::new(1).unwrap()).unwrap()
    }

    fn graph(spec: &[(u64, &str, &[usize])]) -> Graph {
        Graph::new(spec.iter().map(|(l, t, p)| Node { stamp: st(*l), text: t.to_string(), parents: p.to_vec() }).collect())
    }

    #[test]
    fn ancestry_heads_and_mca() {
        // 0 <- 1 <- 2 ; 0 <- 3 ; {2,3} <- 4
        let g = graph(&[(1, "o", &[]), (2, "a", &[0]), (3, "aa", &[1]), (4, "b", &[0]), (5, "m", &[2, 3])]);
        assert_eq!(g.anc(4).iter().collect::<Vec<_>>(), [0, 1, 2, 3, 4]);
        assert_eq!(g.heads([0, 1, 2, 3]), [2, 3]);
        assert_eq!(g.mca(&[2], &[3]), [0]);
        assert_eq!(g.mca(&[4], &[2]), [2]);
        assert_eq!(g.minimal(&NodeSet::from_iter([1, 2, 3])), [1, 3]);
    }

    #[test]
    fn notes_merge_cleanly_and_titles_only_when_equal() {
        let g = graph(&[(1, "a\nb\nc\n", &[]), (2, "A\nb\nc\n", &[0]), (3, "a\nb\nC\n", &[0])]);
        let notes = Merger::new(&g, TextField::Notes);
        assert_eq!(notes.base(&[1], &[2]), "a\nb\nc\n");
        assert_eq!(notes.merged(&[1, 2]).as_deref(), Some("A\nb\nC\n"));
        assert_eq!(Merger::new(&g, TextField::Title).merged(&[1, 2]), None);
        let p = notes.partition(&[1, 2]);
        assert!(p.branches.is_empty());
        assert_eq!(p.shown, "A\nb\nC\n");
    }

    #[test]
    fn a_cycle_in_bad_data_does_not_hang() {
        let g = Graph::new(vec![Node { stamp: st(1), text: "a".into(), parents: vec![1] }, Node { stamp: st(2), text: "b".into(), parents: vec![0] }]);
        assert!(g.anc(0).contains(0) && g.anc(1).contains(1));
        assert_eq!(g.heads([0, 1]).len(), 1, "the kept link makes one an ancestor of the other");
    }

    #[test]
    fn ranking_prefers_the_later_first_divergent_edit() {
        // Side A: 1 then 5 (latest); side B: 3. First divergent edits: A=1, B=3, so B wins although A typed last.
        let g = graph(&[(0, "o", &[]), (1, "a1", &[0]), (3, "b", &[0]), (5, "a2", &[1])]);
        let m = Merger::new(&g, TextField::Title);
        let p = m.partition(&[3, 2]);
        assert_eq!(p.order, [2, 3]);
        assert_eq!(p.winners, [2]);
        assert_eq!(p.branches.len(), 1);
        assert_eq!(p.branches[0].root, 1, "the copy is rooted at A's first divergent edit");
        assert_eq!(p.branches[0].versions.iter().collect::<Vec<_>>(), [1, 3]);
    }
}
