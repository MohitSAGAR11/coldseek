//! Gives every row a second cluster to be found in.
//!
//! A row near the edge of its cluster is missed by queries that probe only the
//! cluster next door. A second copy of its code there is a second chance.
//!
//! The nearest other centroid is a poor choice, because it tends to lie in the
//! same direction from the row, so a query that misses one misses both. SOAR (Sun
//! et al., NeurIPS 2023) also charges for how parallel the two residuals are:
//!
//! ```text
//! cost = |r2|^2 + PENALTY * <r2, r1 / |r1|>^2     r1 = x - first, r2 = x - second
//! ```
//!
//! Of the true top ten among a million papers, 93.2% had a code in the best 48
//! clusters with one copy, and 97.4% with two. Without the second copy, matching
//! the latter took about 128 clusters and more storage requests.

use rayon::prelude::*;

use crate::Matrix;
use crate::kmeans::Cluster;
use crate::simd::dot_f32;

/// Weight of the parallel part. 2 gave the same recall as 1, and 0 gave less.
const PENALTY: f32 = 1.0;

/// For each cluster, the rows from other clusters that it holds a second code of,
/// ascending. Rows are numbered by position: all of the first cluster, then all of
/// the second, and so on. Empty when there is only one cluster.
pub fn second_homes(vectors: &Matrix, clusters: &[Cluster]) -> Vec<Vec<u32>> {
    let norms: Vec<f32> = clusters.iter().map(|c| dot_f32(&c.centroid, &c.centroid)).collect();
    let choices: Vec<Option<usize>> = clusters
        .par_iter()
        .enumerate()
        .flat_map(|(home, c)| c.rows.par_iter().map(move |r| (home, *r)))
        .map(|(home, row)| second_home(vectors.row(row as usize), home, clusters, &norms))
        .collect();
    let mut homes = vec![Vec::new(); clusters.len()];
    for (row, choice) in (0u32..).zip(choices) {
        if let Some(cluster) = choice {
            homes[cluster].push(row);
        }
    }
    homes
}

fn second_home(x: &[f32], home: usize, clusters: &[Cluster], norms: &[f32]) -> Option<usize> {
    let residual: Vec<f32> = x.iter().zip(&clusters[home].centroid).map(|(x, c)| x - c).collect();
    // A row that is its own centroid has no direction, and so no penalty.
    let length = dot_f32(&residual, &residual).sqrt().max(f32::MIN_POSITIVE);
    let (norm, along) = (dot_f32(x, x), dot_f32(x, &residual) / length);
    let mut best = (f32::INFINITY, None);
    for (i, (cluster, centroid_norm)) in clusters.iter().zip(norms).enumerate() {
        let squared = norm + centroid_norm - 2.0 * dot_f32(x, &cluster.centroid);
        // The penalty only adds, so most clusters are out before it is computed.
        if i == home || squared >= best.0 {
            continue;
        }
        let parallel = along - dot_f32(&cluster.centroid, &residual) / length;
        let cost = squared + PENALTY * parallel * parallel;
        if cost < best.0 {
            best = (cost, Some(i));
        }
    }
    best.1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(centroid: [f32; 2], rows: &[u32]) -> Cluster {
        Cluster { centroid: centroid.to_vec(), rows: rows.to_vec() }
    }

    #[test]
    fn a_cluster_on_the_other_side_beats_a_nearer_one_in_the_same_direction() {
        // Seen from the row at the origin, home is to the left, and so is the nearest other.
        let vectors = Matrix { dim: 2, data: vec![0.0, 0.0] };
        let clusters = [cluster([-1.0, 0.0], &[0]), cluster([-1.1, 0.0], &[]), cluster([0.0, 1.2], &[])];
        assert_eq!(second_homes(&vectors, &clusters), vec![vec![], vec![], vec![0]]);
    }

    #[test]
    fn rows_are_numbered_by_position_and_never_stay_home() {
        let vectors = Matrix { dim: 2, data: vec![1.0, 0.0, 0.0, 1.0, 0.9, 0.1] };
        // Positions 0 and 1 are input rows 2 and 0. Position 2 is input row 1.
        let clusters = [cluster([0.95, 0.05], &[2, 0]), cluster([0.0, 1.0], &[1])];
        assert_eq!(second_homes(&vectors, &clusters), vec![vec![2], vec![0, 1]]);
    }

    #[test]
    fn a_single_cluster_has_nowhere_to_spill() {
        let vectors = Matrix { dim: 2, data: vec![1.0, 0.0] };
        assert_eq!(second_homes(&vectors, &[cluster([1.0, 0.0], &[0])]), vec![Vec::<u32>::new()]);
        assert!(second_homes(&vectors, &[]).is_empty());
    }
}
