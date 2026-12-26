use std::collections::HashMap;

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
