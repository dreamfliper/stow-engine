//! FK-3 (`docs/spec.md` §8): which items of a reordered list keep their fractional key and which
//! get new keys. A pure function; a store turns its result into `pos` ops.

use super::frac::{FracError, generate_n_keys_between};

/// For the list `keys` (the items' current keys in the new order, `None` = no key in this list), returns per
/// item `None` when its key is kept and `Some(new key)` when it is re-keyed.
///
/// The kept set is the longest strictly increasing subsequence of existing keys, with the tie-break of FK-3:
/// `len[i] = 1 + max len[j]` over `j < i` with `k[j] < k[i]`; the chain ends at the smallest `i` of maximal
/// `len`; the predecessor of `i` is the smallest `j < i` with `len[j] = len[i] - 1` and `k[j] < k[i]`. Each
/// maximal run of other items between kept neighbours `lo`, `hi` gets `generate_n_keys_between(lo, hi, n)`.
pub fn reorder_keys(keys: &[Option<&str>]) -> Result<Vec<Option<String>>, FracError> {
    let n = keys.len();
    let kept = kept_chain(keys);
    let mut out = vec![None; n];
    let mut i = 0;
    while i < n {
        if kept[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && !kept[i] {
            i += 1;
        }
        let lo = start.checked_sub(1).and_then(|j| keys[j]);
        let hi = if i < n { keys[i] } else { None };
        for (k, key) in generate_n_keys_between(lo, hi, i - start)?.into_iter().enumerate() {
            out[start + k] = Some(key);
        }
    }
    Ok(out)
}

/// The kept chain of FK-3 (the tie-break above), in O(n log n). The quadratic search it replaces
/// took 150 ms for a 10,000-row list (a move in a full Inbox); the chain is the same, element for element (the test
/// `the_fast_chain_is_the_quadratic_one` compares the two on random lists with ties and missing keys).
///
/// `len[i]` is computed with a Fenwick tree of maxima over the keys' ranks (`k[j] < k[i]` is "rank below"). Among the
/// items of one `len`, a later item never has a larger key (it would have a larger `len`), so in index order their
/// keys do not increase: the smallest `j` of `len[i] - 1` with `k[j] < k[i]` is the first one past a binary search,
/// and it is below `i` because the `j` that gave `len[i]` is past it too.
fn kept_chain(keys: &[Option<&str>]) -> Vec<bool> {
    let n = keys.len();
    let mut kept = vec![false; n];
    let mut sorted: Vec<&str> = keys.iter().flatten().copied().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let rank = |k: &str| sorted.binary_search(&k).expect("every key is ranked");
    let mut tree = vec![0usize; sorted.len() + 1];
    let mut len = vec![0usize; n];
    for i in 0..n {
        let Some(ki) = keys[i] else { continue };
        let r = rank(ki);
        let (mut best, mut x) = (0, r);
        while x > 0 {
            best = best.max(tree[x]);
            x &= x - 1;
        }
        len[i] = best + 1;
        let mut x = r + 1;
        while x <= sorted.len() {
            tree[x] = tree[x].max(len[i]);
            x += x & x.wrapping_neg();
        }
    }
    let Some(max) = len.iter().copied().max().filter(|m| *m > 0) else { return kept };
    let mut levels: Vec<Vec<usize>> = vec![Vec::new(); max + 1];
    for (i, l) in len.iter().enumerate() {
        if *l > 0 {
            levels[*l].push(i);
        }
    }
    let mut i = levels[max][0];
    kept[i] = true;
    while len[i] > 1 {
        let ki = keys[i].expect("kept items have keys");
        let level = &levels[len[i] - 1];
        let p = level.partition_point(|&j| keys[j].is_some_and(|kj| kj >= ki));
        let j = level[p];
        debug_assert!(j < i, "a predecessor exists below i");
        i = j;
        kept[i] = true;
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FK-3's chain as it was written first (quadratic): the oracle of `kept_chain`.
    fn kept_chain_quadratic(keys: &[Option<&str>]) -> Vec<bool> {
        let n = keys.len();
        let mut len = vec![0usize; n];
        for i in 0..n {
            let Some(ki) = keys[i] else { continue };
            let best = (0..i).filter(|&j| keys[j].is_some_and(|kj| kj < ki)).map(|j| len[j]).max().unwrap_or(0);
            len[i] = best + 1;
        }
        let mut kept = vec![false; n];
        if let Some(max) = len.iter().copied().max().filter(|m| *m > 0) {
            let mut i = (0..n).find(|&i| len[i] == max).expect("a maximum exists");
            kept[i] = true;
            while len[i] > 1 {
                let ki = keys[i].expect("kept items have keys");
                i = (0..i).find(|&j| len[j] == len[i] - 1 && keys[j].is_some_and(|kj| kj < ki)).expect("a predecessor exists");
                kept[i] = true;
            }
        }
        kept
    }

    #[test]
    fn the_fast_chain_is_the_quadratic_one() {
        // A small alphabet gives many equal keys and many chains of equal length; a third of the items have none.
        let mut seed: u64 = 0x5eed_0f_f4_3d;
        let mut next = |m: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % m
        };
        let alphabet = ["a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7", "Zz", "a0V", "b0"];
        let mut compared = 0;
        for case in 0..4000 {
            let n = (case % 70) as usize;
            let width = 2 + next(alphabet.len() as u64 - 1) as usize;
            let keys: Vec<Option<&str>> = (0..n).map(|_| if next(3) == 0 { None } else { Some(alphabet[next(width as u64) as usize]) }).collect();
            assert_eq!(kept_chain(&keys), kept_chain_quadratic(&keys), "{keys:?}");
            compared += n;
        }
        // Long lists: sorted with a few moved, reversed, and shuffled.
        let many: Vec<String> = (0..3000).map(|i| format!("k{i:05}")).collect();
        let mut lists: Vec<Vec<&str>> = vec![many.iter().map(String::as_str).collect(), many.iter().rev().map(String::as_str).collect()];
        let mut moved: Vec<&str> = many.iter().map(String::as_str).collect();
        for _ in 0..20 {
            let (a, b) = (next(3000) as usize, next(3000) as usize);
            let x = moved.remove(a);
            moved.insert(b, x);
        }
        lists.push(moved);
        let mut shuffled: Vec<&str> = many.iter().map(String::as_str).collect();
        for i in (1..shuffled.len()).rev() {
            shuffled.swap(i, next(i as u64 + 1) as usize);
        }
        lists.push(shuffled);
        for list in lists {
            let keys: Vec<Option<&str>> = list.into_iter().map(Some).collect();
            assert_eq!(kept_chain(&keys), kept_chain_quadratic(&keys));
            compared += keys.len();
        }
        assert!(compared > 100_000);
    }

    #[test]
    fn one_drag_is_one_new_key() {
        // a0 a1 a2 a3 -> move a3 to the front.
        let r = reorder_keys(&[Some("a3"), Some("a0"), Some("a1"), Some("a2")]).unwrap();
        assert_eq!(r.iter().filter(|x| x.is_some()).count(), 1);
        let k = r[0].as_deref().unwrap();
        assert!(k < "a0");
    }

    #[test]
    fn duplicates_and_missing_keys_are_rekeyed() {
        let r = reorder_keys(&[Some("a0"), Some("a0"), None, Some("a1")]).unwrap();
        assert_eq!(r[0], None);
        assert_eq!(r[3], None);
        let (k1, k2) = (r[1].as_deref().unwrap(), r[2].as_deref().unwrap());
        assert!("a0" < k1 && k1 < k2 && k2 < "a1");
        assert_eq!(reorder_keys(&[]).unwrap(), Vec::<Option<String>>::new());
        let fresh = reorder_keys(&[None, None]).unwrap();
        assert!(fresh[0].as_deref().unwrap() < fresh[1].as_deref().unwrap());
    }

    #[test]
    fn the_tie_break_keeps_the_earliest_chain() {
        // a2 a0 a3 a1: increasing pairs (a2,a3), (a0,a3), (a0,a1). len = [1,1,2,2]; end at i=2 (a3);
        // predecessor = smallest j with len 1 and key < a3 = 0 (a2). Kept: a2, a3.
        let r = reorder_keys(&[Some("a2"), Some("a0"), Some("a3"), Some("a1")]).unwrap();
        assert_eq!((r[0].is_none(), r[1].is_some(), r[2].is_none(), r[3].is_some()), (true, true, true, true));
    }
}
