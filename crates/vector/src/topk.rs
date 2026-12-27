//! Keeps the best rows seen so far in bounded memory.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use coldseek_core::ScoredRow;

/// Ordered so the worst kept row is the heap's maximum, ready to be replaced.
struct WorstFirst(ScoredRow);

impl Ord for WorstFirst {
    fn cmp(&self, other: &Self) -> Ordering {
        ScoredRow::best_first(&self.0, &other.0)
    }
}
impl PartialOrd for WorstFirst {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for WorstFirst {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for WorstFirst {}

pub struct TopK {
    limit: usize,
    heap: BinaryHeap<WorstFirst>,
}

impl TopK {
    /// Allocates as rows arrive, so an absurd `limit` costs nothing.
    pub fn new(limit: usize) -> Self {
        Self { limit, heap: BinaryHeap::new() }
    }

    pub fn push(&mut self, row: ScoredRow) {
        if self.heap.len() < self.limit {
            self.heap.push(WorstFirst(row));
            return;
        }
        if let Some(mut worst) = self.heap.peek_mut()
            && ScoredRow::best_first(&row, &worst.0).is_lt()
        {
            *worst = WorstFirst(row);
        }
    }

    /// The score a row must reach to matter, once `limit` rows are held.
    pub fn floor(&self) -> Option<f32> {
        if self.heap.len() < self.limit {
            return None;
        }
        self.heap.peek().map(|w| w.0.score)
    }

    /// False when `push` would certainly ignore the score.
    pub fn wants(&self, score: f32) -> bool {
        self.floor().is_none_or(|floor| score >= floor)
    }

    pub fn into_sorted(self) -> Vec<ScoredRow> {
        self.heap.into_sorted_vec().into_iter().map(|w| w.0).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn matches_a_full_sort(scores in proptest::collection::vec(-5i8..5, 0..100), limit in 0usize..20) {
            let rows: Vec<ScoredRow> =
                scores.iter().enumerate().map(|(i, s)| ScoredRow { row: i as u32, score: f32::from(*s) }).collect();
            let mut top = TopK::new(limit);
            rows.iter().for_each(|r| top.push(*r));
            let mut sorted = rows;
            sorted.sort_by(ScoredRow::best_first);
            let floor = (limit > 0).then(|| sorted.get(limit - 1).map(|r| r.score)).flatten();
            sorted.truncate(limit);
            prop_assert_eq!(top.floor(), floor);
            prop_assert_eq!(top.into_sorted(), sorted);
        }
    }

    #[test]
    fn a_huge_limit_does_not_allocate() {
        let mut top = TopK::new(usize::MAX);
        top.push(ScoredRow { row: 1, score: 0.5 });
        assert_eq!(top.into_sorted().len(), 1);
    }
}
