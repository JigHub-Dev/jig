//! Stable ordering of a union of two ordered lists (shared by `keys` and `set-lines`, contract F2 §A.3).

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

/// Orders the union of `mine` and `theirs`: the skeleton is `theirs`; keys only `mine` has go right
/// after the key that precedes them in `mine`. When both sides add keys at the same point, the two
/// blocks go one after the other, each in the order its side wrote it; the block that sorts first
/// (`Ord` on the whole block) goes first, so merging A into B and B into A gives the same order
/// and nothing is interleaved (review RA3: a negation must stay after the pattern it negates).
///
/// Deletions are the caller's business: this only orders; `base` tells new keys from old ones.
pub fn merge_order<K: Clone + Eq + Hash + Ord>(base: &[K], mine: &[K], theirs: &[K]) -> Vec<K> {
    let base_set: HashSet<&K> = base.iter().collect();
    let mine_set: HashSet<&K> = mine.iter().collect();
    let theirs_set: HashSet<&K> = theirs.iter().collect();
    let position: HashMap<&K, usize> = theirs.iter().enumerate().map(|(i, k)| (k, i)).collect();
    // `slots[p]` holds what goes right before `theirs[p]` (the last slot, after everything).
    let mut slots: Vec<Vec<K>> = vec![Vec::new(); theirs.len() + 1];

    let mut i = 0;
    while i < mine.len() {
        if theirs_set.contains(&mine[i]) {
            i += 1;
            continue;
        }
        // A group of consecutive keys only mine has; the key before it is one of theirs.
        let start = i;
        while i < mine.len() && !theirs_set.contains(&mine[i]) {
            i += 1;
        }
        let group = &mine[start..i];
        let pos = if start == 0 {
            0
        } else {
            position
                .get(&mine[start - 1])
                .map_or(theirs.len(), |p| p + 1)
        };
        // Keys theirs added at the same point: new to theirs and unknown to mine.
        let run = theirs[pos..]
            .iter()
            .take_while(|k| !base_set.contains(k) && !mine_set.contains(k))
            .count();
        // Compared by the keys that are new: a base key in the group is one theirs deleted, and
        // swapping the sides would not see it there (so it must not decide the order).
        let fresh: Vec<&K> = group.iter().filter(|k| !base_set.contains(k)).collect();
        let theirs_block: Vec<&K> = theirs[pos..pos + run].iter().collect();
        if run == 0 || fresh <= theirs_block {
            slots[pos].extend_from_slice(group);
        } else {
            slots[pos + run].extend_from_slice(group);
        }
    }
    let mut result = Vec::with_capacity(theirs.len() + mine.len());
    for (p, slot) in slots.into_iter().enumerate() {
        result.extend(slot);
        if let Some(key) = theirs.get(p) {
            result.push(key.clone());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn mine_only_keys_follow_their_anchor() {
        let base = v("a b c");
        let mine = v("a x b c");
        let theirs = v("a b c d");
        assert_eq!(merge_order(&base, &mine, &theirs), v("a x b c d"));
    }

    #[test]
    fn same_point_additions_are_symmetric() {
        let base = v("a b");
        let mine = v("a b z1");
        let theirs = v("a b z2");
        let ab = merge_order(&base, &mine, &theirs);
        let ba = merge_order(&base, &theirs, &mine);
        assert_eq!(ab, ba);
        assert_eq!(ab, v("a b z1 z2"));
    }

    #[test]
    fn same_point_blocks_keep_their_inner_order_and_are_not_interleaved() {
        let base = v("a");
        let mine = v("a n2 n1");
        let theirs = v("a m");
        let ab = merge_order(&base, &mine, &theirs);
        assert_eq!(ab, v("a m n2 n1"));
        assert_eq!(merge_order(&base, &theirs, &mine), ab);
        // The block that sorts first goes first, whichever side wrote it.
        let mine = v("a logs !logs-keep");
        let theirs = v("a tmp");
        assert_eq!(
            merge_order(&base, &mine, &theirs),
            v("a logs !logs-keep tmp")
        );
    }

    #[test]
    fn leading_insertions_and_deletions_keep_the_skeleton() {
        let base = v("a b");
        assert_eq!(merge_order(&base, &v("n a b"), &v("a b")), v("n a b"));
        // Order only: a key mine deleted is still in the union (the caller drops it).
        assert_eq!(merge_order(&base, &v("a"), &v("a b c")), v("a b c"));
    }
}
