//! Diffs of two versions of a data file, the base and the working copy.
//!
//! A diff pairs each part of the base with its counterpart in the working
//! copy, so a view can draw the two versions side by side with each change
//! in line with what it replaced.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
};

pub mod table;
pub mod tree;

/// The rows of a side-by-side view of two sequences of keys.
///
/// Each row holds the index of a key in `base`, in `working`, or in both. A
/// key both sides hold pairs its two indexes, so a key that moved stays one
/// row. The rows keep the order of `working`, and a key only `base` holds
/// follows every key `base` holds before it, as a removed row stands where
/// it was.
///
/// A key a side repeats pairs copy by copy, the first copy in `base` with the
/// first in `working`, so every index of each side stands in one row.
fn merge_order<K: Eq + Hash>(base: &[K], working: &[K]) -> Vec<(Option<usize>, Option<usize>)> {
    let base = numbered(base);
    let working = numbered(working);
    let base_at: HashMap<(&K, usize), usize> = base
        .iter()
        .enumerate()
        .map(|(at, &key)| (key, at))
        .collect();
    let in_working: HashSet<(&K, usize)> = working.iter().copied().collect();

    let mut used = vec![false; base.len()];
    let mut pairs = Vec::with_capacity(base.len().max(working.len()));
    let (mut i, mut j) = (0, 0);
    while i < base.len() && j < working.len() {
        if used[i] {
            i += 1;
            continue;
        }
        if !in_working.contains(&base[i]) {
            pairs.push((Some(i), None));
            i += 1;
            continue;
        }

        match base_at.get(&working[j]) {
            None => pairs.push((None, Some(j))),
            Some(&at) if at == i => {
                pairs.push((Some(i), Some(j)));
                i += 1;
            },
            Some(&at) => {
                pairs.push((Some(at), Some(j)));
                used[at] = true;
            },
        }
        j += 1;
    }

    pairs.extend(
        (i..base.len())
            .filter(|&at| !used[at])
            .map(|at| (Some(at), None)),
    );
    pairs.extend((j..working.len()).map(|at| (None, Some(at))));
    pairs
}

/// Each of `keys` with the count of its copies before it, which makes every
/// numbered key unique.
fn numbered<K: Eq + Hash>(keys: &[K]) -> Vec<(&K, usize)> {
    let mut copies: HashMap<&K, usize> = HashMap::new();
    keys.iter()
        .map(|key| {
            let seen = copies.entry(key).or_default();
            let copy = *seen;
            *seen += 1;
            (key, copy)
        })
        .collect()
}

/// The rows of a side-by-side view of two sequences of `base` and `working`
/// items paired by position, the longer sequence's extra items standing
/// alone.
fn by_position(base: usize, working: usize) -> Vec<(Option<usize>, Option<usize>)> {
    (0..base.max(working))
        .map(|at| ((at < base).then_some(at), (at < working).then_some(at)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::merge_order;

    #[test]
    fn a_repeated_key_pairs_each_copy_once() {
        assert_eq!(
            merge_order(&["b", "a", "a"], &["a", "a", "b"]),
            [(Some(1), Some(0)), (Some(2), Some(1)), (Some(0), Some(2))]
        );
    }
}
