//! Percentiles and recall, the two calculations every result depends on.

use std::collections::HashSet;

use serde::Serialize;

/// Nearest-rank percentiles of a set of samples, in the unit of the samples.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub samples: usize,
    pub p50: u64,
    pub p95: Option<u64>,
    /// Missing below 100 samples, where it would only repeat the maximum.
    pub p99: Option<u64>,
    pub max: u64,
    pub mean: f64,
}

impl Summary {
    /// `None` when there is nothing to summarize.
    pub fn of(samples: &[u64]) -> Option<Self> {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let max = *sorted.last()?;
        Some(Self {
            samples: sorted.len(),
            p50: nearest_rank(&sorted, 50),
            p95: (sorted.len() >= 20).then(|| nearest_rank(&sorted, 95)),
            p99: (sorted.len() >= 100).then(|| nearest_rank(&sorted, 99)),
            max,
            mean: sorted.iter().map(|s| *s as f64).sum::<f64>() / sorted.len() as f64,
        })
    }
}

/// The smallest sample that is at least as large as `percent` % of all samples.
fn nearest_rank(sorted: &[u64], percent: usize) -> u64 {
    sorted[(sorted.len() * percent).div_ceil(100).max(1) - 1]
}

/// The correct answer for one query, best first.
#[derive(Debug, Clone)]
pub struct Truth {
    /// The top `k` ids, then any that tie with the last of them. Returning a
    /// tied document isn't an error, so it must not count as one.
    pub acceptable: Vec<String>,
    /// How many hits a perfect answer has: `k`, or fewer if a filter leaves less.
    pub expected: usize,
}

impl Truth {
    /// Share of the expected hits that were found. `None` if none exist.
    pub fn recall(&self, found: &[String], k: usize) -> Option<f64> {
        if self.expected == 0 {
            return None;
        }
        let acceptable: HashSet<&str> = self.acceptable.iter().map(String::as_str).collect();
        let distinct: HashSet<&str> = found.iter().take(k).map(String::as_str).collect();
        let correct = distinct.intersection(&acceptable).count().min(self.expected);
        Some(correct as f64 / self.expected as f64)
    }
}

pub fn mean(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(s: &str) -> Vec<String> {
        s.chars().map(String::from).collect()
    }

    #[test]
    fn percentiles_use_nearest_rank_and_ignore_input_order() {
        let samples: Vec<u64> = (1..=100).rev().collect();
        let s = Summary::of(&samples).unwrap();
        assert_eq!((s.p50, s.p95, s.p99, s.max, s.mean), (50, Some(95), Some(99), 100, 50.5));
    }

    #[test]
    fn one_outlier_in_a_thousand_does_not_move_p99() {
        let mut samples = vec![10; 999];
        samples.push(1_000_000);
        let s = Summary::of(&samples).unwrap();
        assert_eq!((s.p99, s.max), (Some(10), 1_000_000));
    }

    #[test]
    fn too_few_samples_give_no_tail_percentiles() {
        let s = Summary::of(&[5, 1, 3]).unwrap();
        assert_eq!((s.p50, s.p95, s.p99, s.max), (3, None, None, 5));
        assert_eq!(Summary::of(&[7]).unwrap().p50, 7);
        assert_eq!(Summary::of(&[]), None);
    }

    #[test]
    fn recall_counts_found_over_expected() {
        let truth = Truth { acceptable: ids("abcd"), expected: 4 };
        assert_eq!(truth.recall(&ids("abxy"), 4), Some(0.5));
        assert_eq!(truth.recall(&ids("dcba"), 4), Some(1.0), "order doesn't matter");
        assert_eq!(truth.recall(&[], 4), Some(0.0));
    }

    #[test]
    fn returning_one_hit_twice_counts_once() {
        let truth = Truth { acceptable: ids("ab"), expected: 2 };
        assert_eq!(truth.recall(&ids("aa"), 2), Some(0.5));
    }

    #[test]
    fn hits_past_k_do_not_help() {
        let truth = Truth { acceptable: ids("ab"), expected: 2 };
        assert_eq!(truth.recall(&ids("xyab"), 2), Some(0.0));
    }

    #[test]
    fn a_tied_document_is_as_good_as_the_one_it_ties_with() {
        let truth = Truth { acceptable: ids("abc"), expected: 2 };
        assert_eq!(truth.recall(&ids("ac"), 2), Some(1.0));
        assert_eq!(truth.recall(&ids("abc"), 3), Some(1.0), "never above 1");
    }

    #[test]
    fn a_filter_that_matches_little_is_scored_on_what_exists() {
        assert_eq!(Truth { acceptable: ids("a"), expected: 1 }.recall(&ids("a"), 10), Some(1.0));
        assert_eq!(Truth { acceptable: vec![], expected: 0 }.recall(&[], 10), None);
    }

    #[test]
    fn mean_of_nothing_is_nothing() {
        assert_eq!(mean(&[]), None);
        assert_eq!(mean(&[1.0, 0.0]), Some(0.5));
    }
}
