//! Combines the vector and the keyword ranking of one query.
//!
//! Reciprocal rank fusion, the usual choice, looks at ranks only. That lets a
//! document in the middle of both lists beat one that matches the query word for
//! word, because the outstanding keyword score of the latter is gone by then. So
//! this uses the scores. `coldseek-bench judged` compares the two.

use std::{collections::HashMap, hash::Hash};

/// How much the keyword list counts, out of 1. On the tuning queries of
/// `coldseek-bench judged`, anything from 0.5 to 0.65 does about as well. The
/// upper end is better at finding a paper by a sentence copied from it, which is
/// what `coldseek-bench quality` does. Measure again if the embedding model
/// changes, since this balances one search against the other.
pub const TEXT_SHARE: f64 = 0.6;

/// Scales the scores of each list from 0 to 1 and adds them up, weighted. Best
/// first, ties broken by key. Lists are sorted best first and don't repeat keys.
///
/// `depth` is the most either list could hold. A document missing from a list
/// counts as 0 there, which is what its last entry counts: the document may have
/// scored just below it. Only a keyword list shorter than `depth` is known to
/// hold every match, so there 0 stands for no match at all.
pub fn fuse_scores<Key: Clone + Eq + Hash + Ord>(
    vector: &[(Key, f32)],
    text: &[(Key, f32)],
    depth: usize,
    text_share: f64,
) -> Vec<(Key, f32)> {
    let last = |list: &[(Key, f32)]| list.last().map_or(0.0, |(_, score)| f64::from(*score));
    let text_floor = if text.len() < depth { 0.0 } else { last(text) };
    let mut fused: HashMap<&Key, f64> = HashMap::new();
    for (list, floor, share) in [(vector, last(vector), 1.0 - text_share), (text, text_floor, text_share)] {
        let range = list.first().map_or(0.0, |(_, best)| f64::from(*best) - floor);
        for (key, score) in list {
            // Without a range all scores are equal, and so all are the best.
            let scaled = if range > 0.0 { (f64::from(*score) - floor) / range } else { 1.0 };
            *fused.entry(key).or_default() += share * scaled;
        }
    }
    let mut fused: Vec<(Key, f32)> = fused.into_iter().map(|(key, score)| (key.clone(), score as f32)).collect();
    fused.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    fused
}

/// The usual constant. It keeps first place in one list from outweighing a good
/// place in both.
const K: f64 = 60.0;

/// Reciprocal rank fusion: `sum(1 / (60 + rank))` over 1-based ranks. Best
/// first, ties broken by key. A key repeated within a list counts at its best
/// rank only.
pub fn fuse<Key: Clone + Eq + std::hash::Hash + Ord>(lists: &[Vec<Key>]) -> Vec<(Key, f32)> {
    let mut scores: HashMap<&Key, (f64, usize)> = HashMap::new();
    for (list_number, list) in lists.iter().enumerate() {
        for (position, key) in list.iter().enumerate() {
            let (score, seen_in) = scores.entry(key).or_insert((0.0, usize::MAX));
            if *seen_in != list_number {
                *score += 1.0 / (K + 1.0 + position as f64);
                *seen_in = list_number;
            }
        }
    }
    let mut fused: Vec<_> = scores.into_iter().map(|(key, (score, _))| (key.clone(), score as f32)).collect();
    fused.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    fused
}
