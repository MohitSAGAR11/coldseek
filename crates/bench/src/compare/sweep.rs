//! The measurement every system goes through in the same way.

use std::time::Instant;

use anyhow::{Context, Result};
use coldseek_vector::Matrix;
use serde::Serialize;

use crate::stats::{Summary, Truth, mean};

/// What to search for, and the correct answers.
pub struct Workload<'a> {
    pub vectors: &'a Matrix,
    pub ids: &'a [String],
    pub queries: &'a Matrix,
    pub answers: &'a [Truth],
    pub k: usize,
    pub target_recall: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Point {
    /// The value of the setting that trades speed for recall.
    pub value: usize,
    pub recall: f64,
    pub client_us: Option<Summary>,
}

#[derive(Debug, Serialize)]
pub struct Sweep {
    pub setting: &'static str,
    /// The first value tried that reaches the target recall. Null if none did.
    pub chosen: Option<Point>,
    pub points: Vec<Point>,
}

impl Workload<'_> {
    /// Runs every query at every value, one at a time. The first pass, at the
    /// largest value, only warms caches. `set` applies a value outside of the
    /// measured time, for systems where that takes a call of its own. `search`
    /// takes a query number and the value, and returns ids.
    pub async fn sweep(
        &self,
        setting: &'static str,
        values: &[usize],
        set: impl AsyncFn(usize) -> Result<()>,
        search: impl AsyncFn(usize, usize) -> Result<Vec<String>>,
    ) -> Result<Sweep> {
        let largest = *values.iter().max().context("no values to try")?;
        set(largest).await?;
        for q in 0..self.queries.rows() {
            search(q, largest).await?;
        }
        let mut points: Vec<Point> = Vec::new();
        for value in values {
            set(*value).await?;
            let (mut times, mut recalls) = (Vec::new(), Vec::new());
            for q in 0..self.queries.rows() {
                let started = Instant::now();
                let found = search(q, *value).await?;
                times.push(started.elapsed().as_micros() as u64);
                recalls.extend(self.answers[q].recall(&found, self.k));
            }
            let recall = mean(&recalls).context("no query has a correct answer")?;
            let point = Point { value: *value, recall, client_us: Summary::of(&times) };
            eprintln!(
                "  {setting}={value}: recall {recall:.4}, p50 {} us",
                point.client_us.as_ref().map_or(0, |c| c.p50)
            );
            points.push(point);
        }
        let chosen = points.iter().find(|p| p.recall >= self.target_recall).cloned();
        Ok(Sweep { setting, chosen, points })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chooses_the_first_value_that_reaches_the_target() {
        let ids: Vec<String> = (0..10).map(|i| i.to_string()).collect();
        let matrix = Matrix { dim: 1, data: vec![1.0; 3] };
        let answers = vec![Truth { acceptable: ids.clone(), expected: 10 }; 3];
        let mut workload =
            Workload { vectors: &matrix, ids: &ids, queries: &matrix, answers: &answers, k: 10, target_recall: 0.75 };
        let current = std::cell::Cell::new(0);
        let set = async |value| {
            current.set(value);
            Ok(())
        };
        let search = async |_, value: usize| {
            assert_eq!(current.get(), value, "the value is applied before searching");
            anyhow::Ok(ids[..value].to_vec())
        };

        let sweep = workload.sweep("ef", &[2, 5, 8, 10], set, search).await.unwrap();
        let expected = [0.2, 0.5, 0.8, 1.0];
        assert!(sweep.points.iter().zip(expected).all(|(p, e)| (p.recall - e).abs() < 1e-9), "{sweep:?}");
        assert_eq!(sweep.chosen.unwrap().value, 8);
        assert_eq!(sweep.points[0].client_us.as_ref().unwrap().samples, 3);

        workload.target_recall = 0.9;
        assert!(workload.sweep("ef", &[2, 5], set, search).await.unwrap().chosen.is_none());
    }
}
