//! Splits the rows into clusters of similar vectors.
//!
//! Centroids are plain means, compared by Euclidean distance. The mean gives the
//! smallest residuals, and the error of a RaBitQ estimate grows with them.
//!
//! Work is spread over rayon in units that do not depend on the thread count, and
//! every sum runs in row order, so the result depends only on input and seed.

mod seed;
mod split;

use rand::{rngs::StdRng, seq::index};
use rayon::prelude::*;

use crate::Matrix;
use crate::simd::dot_f32;

/// Training rows per cluster, so that training time does not grow with the input.
const TRAIN_ROWS_PER_CLUSTER: usize = 128;
/// Seeding visits its rows once per cluster, so it gets a smaller sample.
const SEED_ROWS_PER_CLUSTER: usize = 16;
/// Clusters above this multiple of the average size are split. One huge cluster
/// would dominate both the latency and the bytes of every query that touches it.
const MAX_SIZE_FACTOR: usize = 3;
/// Tiny clusters are cheap to scan, so uneven ones below this size are left alone.
const MIN_SIZE_CAP: usize = 32;
/// Rows handed to a worker at a time.
const CHUNK: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub struct Cluster {
    pub centroid: Vec<f32>,
    /// Input rows, ascending. Never empty.
    pub rows: Vec<u32>,
}

pub fn cluster(vectors: &Matrix, clusters: usize, iterations: usize, rng: &mut StdRng) -> Vec<Cluster> {
    let rows = vectors.rows();
    if rows == 0 {
        return Vec::new();
    }
    let wanted = clusters.clamp(1, rows);
    let sample = sample_rows(rows, wanted.saturating_mul(TRAIN_ROWS_PER_CLUSTER), rng);
    let seeds = sample_rows(sample.len(), wanted.saturating_mul(SEED_ROWS_PER_CLUSTER), rng);
    let seeds: Vec<u32> = seeds.iter().map(|i| sample[*i as usize]).collect();

    let start = seed::plus_plus(vectors, &seeds, wanted, rng);
    let centroids = train(vectors, &sample, start, iterations);
    let all: Vec<u32> = (0..rows as u32).collect();
    let groups = group(&centroids.assign(vectors, &all), &all, centroids.len());

    let cap = max_cluster_size(rows, wanted);
    groups
        .into_par_iter()
        .filter(|rows| !rows.is_empty())
        .flat_map_iter(|rows| split::to_size(vectors, rows, cap))
        .map(|rows| Cluster { centroid: mean(vectors, &rows), rows })
        .collect()
}

/// No cluster returned by `cluster` holds more rows than this.
pub fn max_cluster_size(rows: usize, clusters: usize) -> usize {
    (rows.div_ceil(clusters.max(1)) * MAX_SIZE_FACTOR).max(MIN_SIZE_CAP)
}

/// Ascending, without repeats.
fn sample_rows(rows: usize, amount: usize, rng: &mut StdRng) -> Vec<u32> {
    if amount >= rows {
        return (0..rows as u32).collect();
    }
    let mut picked: Vec<u32> = index::sample(rng, rows, amount).iter().map(|i| i as u32).collect();
    picked.sort_unstable();
    picked
}

/// Lloyd's algorithm on the sample.
fn train(vectors: &Matrix, sample: &[u32], start: Centroids, iterations: usize) -> Centroids {
    let mut centroids = start;
    let mut previous = Vec::new();
    for _ in 0..iterations {
        let nearest = centroids.assign(vectors, sample);
        if nearest == previous {
            break;
        }
        centroids = update(vectors, sample, &nearest, &centroids);
        previous = nearest;
    }
    centroids
}

/// Moves each centroid to the mean of its rows. One that lost all its rows moves
/// to a row that is badly served by its present centroid.
fn update(vectors: &Matrix, sample: &[u32], nearest: &[Nearest], old: &Centroids) -> Centroids {
    let groups = group(nearest, sample, old.len());
    let empty = groups.iter().filter(|g| g.is_empty()).count();
    let mut worst: Vec<usize> = (0..nearest.len()).collect();
    if empty > 0 {
        worst.sort_by(|a, b| nearest[*b].distance.total_cmp(&nearest[*a].distance).then(a.cmp(b)));
    }
    let mut replacements = worst.into_iter().map(|i| vectors.row(sample[i] as usize).to_vec());
    let means: Vec<Option<Vec<f32>>> = groups.par_iter().map(|g| (!g.is_empty()).then(|| mean(vectors, g))).collect();
    let rows = means.into_iter().filter_map(|m| m.or_else(|| replacements.next())).flatten().collect();
    Centroids::new(vectors.dim, rows)
}

/// Splits `rows` by the cluster each was assigned to, keeping their order.
fn group(nearest: &[Nearest], rows: &[u32], clusters: usize) -> Vec<Vec<u32>> {
    let mut groups = vec![Vec::new(); clusters];
    for (n, row) in nearest.iter().zip(rows) {
        groups[n.cluster as usize].push(*row);
    }
    groups
}

fn mean(vectors: &Matrix, rows: &[u32]) -> Vec<f32> {
    let mut sum = vec![0.0f32; vectors.dim];
    for row in rows {
        sum.iter_mut().zip(vectors.row(*row as usize)).for_each(|(s, x)| *s += x);
    }
    let scale = 1.0 / rows.len().max(1) as f32;
    sum.iter_mut().for_each(|s| *s *= scale);
    sum
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Nearest {
    cluster: u32,
    /// Squared Euclidean distance.
    distance: f32,
}

struct Centroids {
    dim: usize,
    data: Vec<f32>,
    norms: Vec<f32>,
}

impl Centroids {
    fn new(dim: usize, data: Vec<f32>) -> Self {
        let norms = data.chunks_exact(dim).map(|c| dot_f32(c, c)).collect();
        Self { dim, data, norms }
    }

    fn len(&self) -> usize {
        self.norms.len()
    }

    /// Ties go to the lower cluster number.
    fn nearest(&self, x: &[f32]) -> Nearest {
        let mut best = Nearest { cluster: 0, distance: f32::INFINITY };
        for (i, (c, norm)) in self.data.chunks_exact(self.dim).zip(&self.norms).enumerate() {
            let distance = norm - 2.0 * dot_f32(x, c);
            if distance < best.distance {
                best = Nearest { cluster: i as u32, distance };
            }
        }
        Nearest { distance: best.distance + dot_f32(x, x), ..best }
    }

    fn assign(&self, vectors: &Matrix, rows: &[u32]) -> Vec<Nearest> {
        rows.par_chunks(CHUNK).flat_map_iter(|c| c.iter().map(|r| self.nearest(vectors.row(*r as usize)))).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};

    /// `per_blob` rows around each of `blobs` well separated corners.
    fn blobs(blobs: usize, per_blob: usize, dim: usize) -> Matrix {
        let mut rng = StdRng::seed_from_u64(3);
        let mut data = Vec::new();
        for b in 0..blobs {
            for _ in 0..per_blob {
                data.extend((0..dim).map(|i| f32::from(u8::from(i == b)) + rng.random_range(-0.05..0.05)));
            }
        }
        Matrix { dim, data }
    }

    fn run(m: &Matrix, clusters: usize) -> Vec<Cluster> {
        cluster(m, clusters, 10, &mut StdRng::seed_from_u64(1))
    }

    fn assert_partition(clusters: &[Cluster], rows: usize) {
        let mut seen: Vec<u32> = clusters.iter().flat_map(|c| c.rows.iter().copied()).collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..rows as u32).collect::<Vec<_>>());
        assert!(clusters.iter().all(|c| !c.rows.is_empty() && c.rows.is_sorted()));
    }

    #[test]
    fn separated_groups_are_recovered() {
        let m = blobs(8, 40, 16);
        let clusters = run(&m, 8);
        assert_partition(&clusters, 320);
        assert_eq!(clusters.len(), 8);
        for c in &clusters {
            assert!(c.rows.iter().all(|r| r / 40 == c.rows[0] / 40), "mixed cluster {:?}", c.rows);
        }
    }

    #[test]
    fn no_cluster_exceeds_the_cap() {
        // Nine tenths of the rows are nearly the same vector.
        let mut m = blobs(1, 1800, 16);
        m.data.extend(blobs(10, 20, 16).data);
        let clusters = run(&m, 20);
        assert_partition(&clusters, 2000);
        let cap = max_cluster_size(2000, 20);
        let largest = clusters.iter().map(|c| c.rows.len()).max().unwrap_or(0);
        assert!(largest <= cap, "{largest} rows, cap {cap}");
    }

    #[test]
    fn identical_rows_still_respect_the_cap() {
        let m = Matrix { dim: 4, data: [0.5; 4].repeat(1000) };
        let clusters = run(&m, 10);
        assert_partition(&clusters, 1000);
        assert!(clusters.iter().all(|c| c.rows.len() <= max_cluster_size(1000, 10)));
        assert!(clusters.iter().all(|c| c.centroid.iter().all(|x| (x - 0.5).abs() < 1e-5)));
    }

    #[test]
    fn small_inputs_work() {
        assert!(run(&Matrix { dim: 4, data: vec![] }, 5).is_empty());
        let one = Matrix { dim: 4, data: vec![1.0, 0.0, 0.0, 0.0] };
        assert_partition(&run(&one, 5), 1);
        assert_partition(&run(&blobs(3, 1, 4), 50), 3);
    }

    #[test]
    fn a_cluster_that_loses_its_rows_is_moved_to_a_far_row() {
        let m = blobs(2, 10, 4);
        let sample: Vec<u32> = (0..20).collect();
        // The second centroid is nowhere near any row.
        let start = Centroids::new(4, vec![0.5, 0.5, 0.0, 0.0, -9.0, -9.0, -9.0, -9.0]);
        let after = update(&m, &sample, &start.assign(&m, &sample), &start);
        assert_eq!(after.len(), 2);
        let groups = group(&after.assign(&m, &sample), &sample, 2);
        assert!(groups.iter().all(|g| !g.is_empty()));
    }
}
