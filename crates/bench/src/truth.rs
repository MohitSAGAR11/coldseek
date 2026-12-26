//! Exact answers, found by comparing every query with every vector.

use coldseek_core::ScoredRow;
use coldseek_vector::Matrix;
use rayon::prelude::*;
use roaring::RoaringBitmap;

use crate::stats::Truth;

/// `coldseek_vector::exact` in real runs. A parameter, so that tests of this
/// tool don't depend on the code it measures.
pub type Exact = fn(&Matrix, &[f32], usize, Option<&RoaringBitmap>) -> Vec<ScoredRow>;

/// Scores this close are a tie. It is about the rounding error of a dot product
/// in f32, which depends on the order of summation.
const TIE: f32 = 1e-6;
/// How far past `k` to look for ties.
const EXTRA: usize = 10;

pub struct TruthSource<'a> {
    pub vectors: &'a Matrix,
    pub id_of: &'a (dyn Fn(u32) -> String + Sync),
    pub exact: Exact,
}

impl TruthSource<'_> {
    pub fn answers(&self, queries: &Matrix, k: usize, allow: Option<&RoaringBitmap>) -> Vec<Truth> {
        (0..queries.rows())
            .into_par_iter()
            .map(|q| {
                let hits = (self.exact)(self.vectors, queries.row(q), k + EXTRA, allow);
                let expected = hits.len().min(k);
                let limit = expected.checked_sub(1).map_or(f32::INFINITY, |last| hits[last].score - TIE);
                let acceptable = hits.iter().take_while(|h| h.score >= limit).map(|h| (self.id_of)(h.row)).collect();
                Truth { acceptable, expected }
            })
            .collect()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Deliberately simple: this is what other results are checked against.
    pub fn reference(vectors: &Matrix, query: &[f32], k: usize, allow: Option<&RoaringBitmap>) -> Vec<ScoredRow> {
        let score = |r: u32| vectors.row(r as usize).iter().zip(query).map(|(a, b)| a * b).sum();
        let mut all: Vec<ScoredRow> = (0..vectors.rows() as u32)
            .filter(|r| allow.is_none_or(|a| a.contains(*r)))
            .map(|row| ScoredRow { row, score: score(row) })
            .collect();
        all.sort_by(ScoredRow::best_first);
        all.truncate(k);
        all
    }

    fn answers(data: Vec<f32>, k: usize, allow: Option<&RoaringBitmap>) -> Truth {
        let vectors = Matrix { dim: 1, data };
        let source = TruthSource { vectors: &vectors, id_of: &|r| r.to_string(), exact: reference };
        source.answers(&Matrix { dim: 1, data: vec![1.0] }, k, allow).remove(0)
    }

    #[test]
    fn the_best_k_are_listed_best_first() {
        let truth = answers(vec![0.1, 0.9, 0.5, 0.7], 2, None);
        assert_eq!((truth.acceptable, truth.expected), (vec!["1".into(), "3".into()], 2));
    }

    #[test]
    fn ties_with_the_last_place_are_acceptable_too() {
        let truth = answers(vec![0.9, 0.5, 0.5, 0.5, 0.1], 2, None);
        assert_eq!((truth.acceptable.len(), truth.expected), (4, 2));
    }

    #[test]
    fn a_filter_limits_what_can_be_expected() {
        let truth = answers(vec![0.9, 0.5, 0.4], 2, Some(&RoaringBitmap::from([2])));
        assert_eq!((truth.acceptable, truth.expected), (vec!["2".into()], 1));
        assert_eq!(answers(vec![0.9], 2, Some(&RoaringBitmap::new())).expected, 0);
    }
}
