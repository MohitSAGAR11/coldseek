//! Decides the order of clusters in the file, and of rows inside each cluster.
//!
//! A query probes clusters that are close to each other and reranks rows that are
//! close to each other. If those are also neighbours in the file, one storage
//! request covers several of them.

use rayon::prelude::*;

use crate::Matrix;
use crate::kmeans::Cluster;
use crate::simd::dot_f32;

/// Returns the same clusters with the same rows, rearranged.
pub fn arrange(vectors: &Matrix, clusters: &[Cluster]) -> Vec<Cluster> {
    let centroids: Vec<&[f32]> = clusters.iter().map(|c| &c.centroid[..]).collect();
    tour(&centroids)
        .into_par_iter()
        .map(|i| {
            let Cluster { centroid, rows } = &clusters[i];
            let members: Vec<&[f32]> = rows.iter().map(|r| vectors.row(*r as usize)).collect();
            Cluster { centroid: centroid.clone(), rows: tour(&members).into_iter().map(|j| rows[j]).collect() }
        })
        .collect()
}

/// Visits every point once, starting at the first and always moving to the
/// nearest one left. Quadratic, which is fine for a few thousand points.
fn tour(points: &[&[f32]]) -> Vec<usize> {
    let norms: Vec<f32> = points.iter().map(|p| dot_f32(p, p)).collect();
    let mut left: Vec<usize> = (0..points.len()).collect();
    let mut path = Vec::with_capacity(points.len());
    let mut next = 0;
    while !left.is_empty() {
        let here = left.swap_remove(next);
        path.push(here);
        let distance = |i: &usize| norms[*i] - 2.0 * dot_f32(points[here], points[*i]);
        next = left
            .iter()
            .map(distance)
            .enumerate()
            .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)))
            .map_or(0, |(position, _)| position);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn points_on_a_line_are_visited_in_order() {
        let points: Vec<Vec<f32>> = [0.0, 5.0, 1.0, 4.0, 2.0, 3.0].iter().map(|x| vec![*x, 1.0]).collect();
        let views: Vec<&[f32]> = points.iter().map(|p| &p[..]).collect();
        assert_eq!(tour(&views), vec![0, 2, 4, 5, 3, 1]);
    }

    proptest! {
        #[test]
        fn every_point_is_visited_once(points in proptest::collection::vec(proptest::array::uniform3(-1.0f32..1.0), 0..40)) {
            let views: Vec<&[f32]> = points.iter().map(|p| &p[..]).collect();
            let mut path = tour(&views);
            path.sort_unstable();
            prop_assert_eq!(path, (0..points.len()).collect::<Vec<_>>());
        }
    }

    #[test]
    fn clusters_keep_their_rows_and_centroids() {
        let vectors = Matrix { dim: 1, data: vec![0.0, 9.0, 2.0, 1.0, 8.0] };
        let clusters =
            [Cluster { centroid: vec![1.0], rows: vec![0, 2, 3] }, Cluster { centroid: vec![8.5], rows: vec![1, 4] }];
        let arranged = arrange(&vectors, &clusters);
        assert_eq!(arranged[0], Cluster { centroid: vec![1.0], rows: vec![0, 3, 2] });
        assert_eq!(arranged[1], clusters[1]);
    }
}
