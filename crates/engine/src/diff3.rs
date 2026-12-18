//! Line-based three-way merge (`docs/spec.md` §7.4 and TX5, pinned as part of rules version 1).
//!
//! - Atoms are lines, split on `\n`; a trailing `\n` gives a final empty atom, so the final newline round-trips.
//!   `\r` stays part of its line.
//! - Two-way matching: Myers' greedy forward O(ND) shortest edit script (Myers 1986). Its only choice point is
//!   the step into diagonal `k` when the furthest-reaching points of diagonals `k-1` and `k+1` are equally far:
//!   this takes the step from `k-1`, which is a **deletion** and comes from the **lower** diagonal (the spec's
//!   two tie-break phrases describe this one rule). There is no prefix/suffix trimming: trimming a common
//!   suffix can change which of two equal lines is matched, so it would change results.
//! - Chunks and their classes: Khanna, Kunal and Pierce, "A Formal Investigation of Diff3" §3. Output: stable
//!   gives O, changed in A gives A, changed in B gives B, falsely conflicting gives A (both sides agree; GNU
//!   `diff3 -m` does the same), truly conflicting is a conflict.
//!
//! Written here with no crate, because the matching decides the merged text, and that text has to be the same
//! on every device and every app version. Memory: the trace is O(D²) where D is the edit distance.

use std::ops::Range;

/// `s` split into line atoms.
pub fn split_lines(s: &str) -> Vec<&str> {
    s.split('\n').collect()
}

/// The inverse of `split_lines`.
pub fn join_lines(lines: &[&str]) -> String {
    lines.join("\n")
}

/// Myers' greedy shortest edit script from `a` to `b`, as the list of matched index pairs `(i, j)` with
/// `a[i] == b[j]`, strictly increasing in both.
pub fn myers_matches<T: PartialEq>(a: &[T], b: &[T]) -> Vec<(usize, usize)> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = n + m;
    let offset = max + 1;
    // v[k + offset] = the furthest x reached on diagonal k (y = x - k).
    let mut v = vec![0isize; (2 * max + 3) as usize];
    // trace[d][k + d] = v[k] after round d, for k in -d..=d.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let mut end_d = 0;
    'rounds: for d in 0..=max {
        for k in (-d..=d).step_by(2) {
            let from_above = k == -d || (k != d && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize]);
            let mut x = if from_above { v[(k + 1 + offset) as usize] } else { v[(k - 1 + offset) as usize] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[(k + offset) as usize] = x;
            if x >= n && y >= m {
                trace.push((-d..=d).map(|kk| v[(kk + offset) as usize]).collect());
                end_d = d;
                break 'rounds;
            }
        }
        trace.push((-d..=d).map(|kk| v[(kk + offset) as usize]).collect());
    }

    // Walk back from (n, m), replaying each round's decision on the previous round's values.
    let mut matches = Vec::new();
    let (mut x, mut k) = (n, n - m);
    for d in (0..=end_d).rev() {
        let (x_start, k_prev) = if d == 0 {
            (0, 0)
        } else {
            let prev = &trace[(d - 1) as usize];
            let at = |kk: isize| prev[(kk + d - 1) as usize];
            let from_above = k == -d || (k != d && at(k - 1) < at(k + 1));
            if from_above { (at(k + 1), k + 1) } else { (at(k - 1) + 1, k - 1) }
        };
        // The snake of this round runs from x_start to x along diagonal k.
        let mut xx = x;
        while xx > x_start {
            xx -= 1;
            matches.push((xx as usize, (xx - k) as usize));
        }
        if d > 0 {
            let prev = &trace[(d - 1) as usize];
            x = prev[(k_prev + d - 1) as usize];
            k = k_prev;
        }
    }
    matches.reverse();
    matches
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkKind {
    Stable,
    ChangedA,
    ChangedB,
    FalseConflict,
    TrueConflict,
}

/// One chunk of the diff3 parse: line ranges in O, A and B.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub kind: ChunkKind,
    pub o: Range<usize>,
    pub a: Range<usize>,
    pub b: Range<usize>,
}

/// The diff3 parse of `(o, a, b)` into maximal stable and unstable chunks, with each unstable chunk classified.
pub fn chunks<T: PartialEq>(o: &[T], a: &[T], b: &[T]) -> Vec<Chunk> {
    let mut ma: Vec<Option<usize>> = vec![None; o.len()];
    for (i, j) in myers_matches(o, a) {
        ma[i] = Some(j);
    }
    let mut mb: Vec<Option<usize>> = vec![None; o.len()];
    for (i, j) in myers_matches(o, b) {
        mb[i] = Some(j);
    }
    let classify = |or: &Range<usize>, ar: &Range<usize>, br: &Range<usize>| {
        let (os, as_, bs) = (&o[or.clone()], &a[ar.clone()], &b[br.clone()]);
        match (as_ == os, bs == os) {
            (true, true) => ChunkKind::Stable,
            (true, false) => ChunkKind::ChangedB,
            (false, true) => ChunkKind::ChangedA,
            (false, false) if as_ == bs => ChunkKind::FalseConflict,
            (false, false) => ChunkKind::TrueConflict,
        }
    };
    let mut out = Vec::new();
    let (mut lo, mut la, mut lb) = (0usize, 0usize, 0usize);
    loop {
        // The longest run of O lines matched in both, in step.
        let mut i = 0;
        while lo + i < o.len() && la + i < a.len() && lb + i < b.len() && ma[lo + i] == Some(la + i) && mb[lo + i] == Some(lb + i) {
            i += 1;
        }
        if i > 0 {
            out.push(Chunk { kind: ChunkKind::Stable, o: lo..lo + i, a: la..la + i, b: lb..lb + i });
            (lo, la, lb) = (lo + i, la + i, lb + i);
            continue;
        }
        if lo == o.len() && la == a.len() && lb == b.len() {
            break;
        }
        // Unstable: up to the next O line matched in both (monotone matchings put its partners past la, lb).
        match (lo..o.len()).find(|&j| ma[j].is_some() && mb[j].is_some()) {
            None => {
                let (or, ar, br) = (lo..o.len(), la..a.len(), lb..b.len());
                out.push(Chunk { kind: classify(&or, &ar, &br), o: or, a: ar, b: br });
                break;
            }
            Some(j) => {
                let (k, l) = (ma[j].unwrap_or(la), mb[j].unwrap_or(lb));
                let (or, ar, br) = (lo..j, la..k, lb..l);
                out.push(Chunk { kind: classify(&or, &ar, &br), o: or, a: ar, b: br });
                (lo, la, lb) = (j, k, l);
            }
        }
    }
    out
}

/// The result of a three-way merge of texts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Merge {
    /// No truly conflicting chunk: the merged text.
    Clean(String),
    /// At least one truly conflicting chunk (a split in the spec's replay rules). The chunks are kept so
    /// callers and tests can see where.
    Conflict(Vec<Chunk>),
}

/// `diff3(O = base, A = ours, B = theirs)` on lines.
pub fn merge(base: &str, a: &str, b: &str) -> Merge {
    let (ol, al, bl) = (split_lines(base), split_lines(a), split_lines(b));
    let parsed = chunks(&ol, &al, &bl);
    if parsed.iter().any(|c| c.kind == ChunkKind::TrueConflict) {
        return Merge::Conflict(parsed);
    }
    let mut lines: Vec<&str> = Vec::new();
    for c in &parsed {
        match c.kind {
            ChunkKind::Stable => lines.extend(&ol[c.o.clone()]),
            ChunkKind::ChangedA | ChunkKind::FalseConflict => lines.extend(&al[c.a.clone()]),
            ChunkKind::ChangedB => lines.extend(&bl[c.b.clone()]),
            ChunkKind::TrueConflict => unreachable!("handled above"),
        }
    }
    Merge::Clean(join_lines(&lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean(o: &str, a: &str, b: &str) -> String {
        match merge(o, a, b) {
            Merge::Clean(s) => s,
            Merge::Conflict(c) => panic!("unexpected conflict for {o:?} {a:?} {b:?}: {c:?}"),
        }
    }

    fn conflicts(o: &str, a: &str, b: &str) -> bool {
        matches!(merge(o, a, b), Merge::Conflict(_))
    }

    /// Edit-script length implied by a matching (deletions + insertions).
    fn edits(n: usize, m: usize, matches: &[(usize, usize)]) -> usize {
        n + m - 2 * matches.len()
    }

    /// Plain LCS length by dynamic programming, to check that Myers is minimal.
    fn lcs(a: &[char], b: &[char]) -> usize {
        let mut t = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                t[i][j] = if a[i] == b[j] { t[i + 1][j + 1] + 1 } else { t[i + 1][j].max(t[i][j + 1]) };
            }
        }
        t[0][0]
    }

    #[test]
    fn myers_matches_myers_paper_example() {
        // Myers 1986, Fig. 1: A = abcabba, B = cbabac, D = 5.
        let a: Vec<char> = "abcabba".chars().collect();
        let b: Vec<char> = "cbabac".chars().collect();
        let m = myers_matches(&a, &b);
        assert_eq!(edits(a.len(), b.len(), &m), 5);
        assert!(m.iter().all(|&(i, j)| a[i] == b[j]));
        assert!(m.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1));
        // With deletion first on ties the script is: -a -b c +b a b -b a +c, i.e. these matches:
        assert_eq!(m, vec![(2, 0), (3, 2), (4, 3), (6, 4)]);
    }

    #[test]
    fn myers_is_minimal_and_valid_on_many_inputs() {
        // A fixed pseudo-random set over a 3-letter alphabet (many equal lines, many ties).
        let mut seed: u64 = 7;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for _ in 0..500 {
            let a: Vec<char> = (0..next(9)).map(|_| (b'a' + next(3) as u8) as char).collect();
            let b: Vec<char> = (0..next(9)).map(|_| (b'a' + next(3) as u8) as char).collect();
            let m = myers_matches(&a, &b);
            assert!(m.iter().all(|&(i, j)| a[i] == b[j]), "{a:?} {b:?}");
            assert!(m.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1), "{a:?} {b:?}");
            assert_eq!(m.len(), lcs(&a, &b), "{a:?} {b:?}");
        }
    }

    #[test]
    fn myers_tie_break_prefers_deletion_then_insertion() {
        // A one-line replacement: "-x +y" (delete first), with the equal lines around it matched.
        let a = ["p", "x", "q"];
        let b = ["p", "y", "q"];
        assert_eq!(myers_matches(&a, &b), vec![(0, 0), (2, 2)]);
        // Two equal candidates: the greedy forward walk matches the first occurrence.
        assert_eq!(myers_matches(&["a"], &["a", "a"]), vec![(0, 0)]);
        assert_eq!(myers_matches(&["a", "a"], &["a"]), vec![(0, 0)]);
        // Swap of two lines: "a b" -> "b a" keeps "a" (deleting first means the walk goes right on the tie).
        assert_eq!(myers_matches(&["a", "b"], &["b", "a"]), vec![(1, 0)]);
        let empty: [&str; 0] = [];
        assert_eq!(myers_matches(&empty, &empty), vec![]);
        assert_eq!(myers_matches(&["a"], &empty), vec![]);
        assert_eq!(myers_matches(&empty, &["a"]), vec![]);
    }

    #[test]
    fn split_and_join_round_trip_including_the_final_newline() {
        for s in ["", "a", "a\n", "a\nb", "a\n\nb\n", "\n", "a\r\nb\r\n", "中文\n🙂"] {
            assert_eq!(join_lines(&split_lines(s)), s);
        }
        assert_eq!(split_lines("a\n"), ["a", ""]);
        assert_eq!(split_lines("a\r\nb"), ["a\r", "b"]);
    }

    #[test]
    fn clean_merges() {
        // Different parts change.
        assert_eq!(clean("1\n2\n3\n4\n5", "1\nTWO\n3\n4\n5", "1\n2\n3\n4\nFIVE"), "1\nTWO\n3\n4\nFIVE");
        // Only one side changed.
        assert_eq!(clean("a\nb", "a\nb", "a\nb\nc"), "a\nb\nc");
        assert_eq!(clean("a\nb", "a\nB", "a\nb"), "a\nB");
        // Nothing changed.
        assert_eq!(clean("a\nb", "a\nb", "a\nb"), "a\nb");
        // Insertions at different places, and a deletion elsewhere.
        assert_eq!(clean("a\nb\nc\nd", "x\na\nb\nc\nd", "a\nb\nc"), "x\na\nb\nc");
        // The spec's §6.2 example: B appended a line to the base its author started from.
        assert_eq!(clean("2 litres", "2 litres", "2 litres\noat"), "2 litres\noat");
        // CJK lines.
        assert_eq!(clean("買牛奶\n買蛋\n買麵包", "買牛奶 兩瓶\n買蛋\n買麵包", "買牛奶\n買蛋\n買麵包 全麥"), "買牛奶 兩瓶\n買蛋\n買麵包 全麥");
    }

    #[test]
    fn false_conflicts_take_the_agreed_text() {
        // Both sides made the same edit.
        assert_eq!(clean("a\nb\nc", "a\nB\nc", "a\nB\nc"), "a\nB\nc");
        // Both appended the same line, and one side also changed an earlier line far away.
        assert_eq!(clean("a\nb\nc\nd", "A\nb\nc\nd\ne", "a\nb\nc\nd\ne"), "A\nb\nc\nd\ne");
        let parsed = chunks(&["a", "b"], &["a", "X"], &["a", "X"]);
        assert_eq!(parsed.iter().map(|c| c.kind).collect::<Vec<_>>(), [ChunkKind::Stable, ChunkKind::FalseConflict]);
    }

    #[test]
    fn true_conflicts() {
        // Both changed the same line differently.
        assert!(conflicts("a\nb\nc", "a\nX\nc", "a\nY\nc"));
        // Both inserted at the same position.
        assert!(conflicts("a\nb", "a\nX\nb", "a\nY\nb"));
        // Adjacent edits touch in O: one side edits b, the other edits c.
        assert!(conflicts("a\nb\nc", "a\nB\nc", "a\nb\nC"));
        // One side edits a line next to a line the other side deleted.
        assert!(conflicts("a\nb\nc\nd", "a\nB\nc\nd", "a\nd"));
        // Edit versus delete of the same line.
        assert!(conflicts("a\nb\nc", "a\nB\nc", "a\nc"));
        // Whole-text replacement on both sides.
        assert!(conflicts("x", "y", "z"));
        // A one-line text edited on both sides (titles have this shape).
        let parsed = chunks(&["t"], &["t A"], &["t B"]);
        assert_eq!(parsed, vec![Chunk { kind: ChunkKind::TrueConflict, o: 0..1, a: 0..1, b: 0..1 }]);
    }

    #[test]
    fn final_newline_and_crlf() {
        // One side adds a final newline, the other edits the first line: separate parts.
        assert_eq!(clean("a\nb\nc", "A\nb\nc", "a\nb\nc\n"), "A\nb\nc\n");
        // Removing the final newline on one side.
        assert_eq!(clean("a\nb\n", "a\nb", "a\nb\n"), "a\nb");
        // "\r" is part of the line: a line ending change is an edit of that line.
        assert!(conflicts("a\nb\nc", "a\r\nb\nc", "a\nB\nc"));
        assert_eq!(clean("a\r\nb\r\nc\r\nd", "a\r\nB\r\nc\r\nd", "a\r\nb\r\nc\r\nD"), "a\r\nB\r\nc\r\nD");
    }

    #[test]
    fn empty_texts() {
        assert_eq!(clean("", "", "x"), "x");
        assert_eq!(clean("", "x", ""), "x");
        assert_eq!(clean("", "x", "x"), "x");
        assert!(conflicts("", "x", "y"));
        assert_eq!(clean("a", "", "a"), "");
    }

    #[test]
    fn merge_is_symmetric_in_a_and_b_when_clean() {
        let texts = ["", "a", "a\nb", "a\nb\nc", "a\nB\nc", "a\nb\nc\nd", "x\na\nb", "a\nb\n", "b\nc"];
        for o in texts {
            for a in texts {
                for b in texts {
                    match (merge(o, a, b), merge(o, b, a)) {
                        (Merge::Clean(x), Merge::Clean(y)) => assert_eq!(x, y, "{o:?} {a:?} {b:?}"),
                        (Merge::Conflict(_), Merge::Conflict(_)) => {}
                        (x, y) => panic!("asymmetric for {o:?} {a:?} {b:?}: {x:?} / {y:?}"),
                    }
                }
            }
        }
    }

    #[test]
    fn merging_with_an_unchanged_side_returns_the_other_side() {
        let texts = ["", "a", "a\nb", "a\nb\nc", "a\nB\nc", "x\na\nb", "a\nb\n", "b\na", "a\na\nb"];
        for o in texts {
            for b in texts {
                assert_eq!(clean(o, o, b), b, "{o:?} -> {b:?}");
                assert_eq!(clean(o, b, o), b, "{o:?} -> {b:?}");
                assert_eq!(clean(o, b, b), b, "{o:?} -> {b:?}");
            }
        }
    }
}
