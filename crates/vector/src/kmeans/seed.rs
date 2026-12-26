//! k-means++ seeding: each new centre is drawn with probability proportional to
//! its squared distance from the centres chosen so far.

use rand::{Rng, rngs::StdRng};
use rayon::prelude::*;

use super::{CHUNK, Centroids};
use crate::Matrix;
use crate::simd::dot_f32;

/// Below this total squared distance every row already sits on a centre.
const NOTHING_LEFT: f64 = 1e-9;

/// Returns fewer than `wanted` centres when there are not that many distinct rows.
pub fn plus_plus(vectors: &Matrix, rows: &[u32], wanted: usize, rng: &mut StdRng) -> Centroids {
    let mut picked: Vec<f32> = Vec::with_capacity(wanted.min(rows.len()) * vectors.dim);
    let mut distances = vec![f32::INFINITY; rows.len()];
    let mut next = rng.random_range(0..rows.len());
    for _ in 0..wanted.min(rows.len()) {
        let center = vectors.row(rows[next] as usize);
        picked.extend_from_slice(center);
        lower(vectors, rows, center, &mut distances);
        let total: f64 = distances.iter().map(|d| f64::from(*d)).sum();
        if total <= NOTHING_LEFT {
            break;
        }
        next = draw(&distances, rng.random::<f64>() * total);
    }
    Centroids::new(vectors.dim, picked)
}

fn lower(vectors: &Matrix, rows: &[u32], center: &[f32], distances: &mut [f32]) {
    let norm = dot_f32(center, center);
    distances.par_chunks_mut(CHUNK).zip(rows.par_chunks(CHUNK)).for_each(|(distances, rows)| {
        for (d, row) in distances.iter_mut().zip(rows) {
            let x = vectors.row(*row as usize);
            *d = d.min((dot_f32(x, x) + norm - 2.0 * dot_f32(x, center)).max(0.0));
        }
    });
}

/// The row whose slice of the running total contains `target`.
fn draw(distances: &[f32], target: f64) -> usize {
    let mut running = 0.0;
    let mut last = 0;
    for (i, d) in distances.iter().enumerate().filter(|(_, d)| **d > 0.0) {
        running += f64::from(*d);
        last = i;
        if running > target {
            break;
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn repeated_rows_are_never_picked_twice() {
        let mut data = [1.0, 0.0].repeat(50);
        data.extend([0.0, 1.0].repeat(50));
        let m = Matrix { dim: 2, data };
        let rows: Vec<u32> = (0..100).collect();
        let centers = plus_plus(&m, &rows, 10, &mut StdRng::seed_from_u64(5));
        assert_eq!(centers.len(), 2, "only two distinct rows exist");
    }

    #[test]
    fn a_draw_never_lands_on_a_zero_weight_row() {
        let weights = [0.0, 2.0, 0.0, 3.0, 0.0];
        assert_eq!(draw(&weights, 0.0), 1);
        assert_eq!(draw(&weights, 1.9), 1);
        assert_eq!(draw(&weights, 2.0), 3);
        assert_eq!(draw(&weights, 5.0), 3, "rounding can push the target to the very end");
    }
}
