//! Turns a matrix into a segment's vector file.

use std::ops::Range;

use coldseek_core::{ContainerWriter, Error, Result, container::kind};
use rand::{SeedableRng, rngs::StdRng};
use rayon::prelude::*;

use crate::arrange::arrange;
use crate::kmeans;
use crate::layout::{self, MAX_DIM, Shape};
use crate::rabitq::Encoder;
use crate::rotation::Rotation;
use crate::simd::dot_f32;
use crate::spill::second_homes;
use crate::{BuildParams, BuiltVectors, Matrix};

/// Clusters per square root of the row count. More clusters read fewer bytes for the
/// same recall, though not in fewer requests, so this takes about what the memory
/// budget allows: at 1M rows and 256 dimensions the hot part is 2.6 MB of the
/// permitted 3 MB.
const CLUSTERS_PER_SQRT: f64 = 2.5;
/// How far a squared length may stray from 1, to allow for f32 rounding.
const UNIT_TOLERANCE: f32 = 1e-2;

/// Deterministic for a given input and seed, whatever the number of threads.
pub fn build(vectors: &Matrix, params: &BuildParams) -> Result<BuiltVectors> {
    validate(vectors)?;
    let mut rng = StdRng::seed_from_u64(params.seed);
    let rotation = Rotation::random(vectors.dim, &mut rng);
    let wanted = params.clusters.unwrap_or_else(|| default_clusters(vectors.rows()));
    let clusters = arrange(vectors, &kmeans::cluster(vectors, wanted, params.iterations, &mut rng));
    let guests = second_homes(vectors, &clusters);
    let order: Vec<u32> = clusters.iter().flat_map(|c| c.rows.iter().copied()).collect();
    let shape = Shape { dim: vectors.dim, rows: order.len(), clusters: clusters.len() };

    let first_rows: Vec<usize> = clusters
        .iter()
        .scan(0, |next, c| {
            let first = *next;
            *next += c.rows.len();
            Some(first)
        })
        .collect();
    let encoder = ClusterEncoder { vectors, rotation: &rotation, order: &order };
    let (codes, records): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (&clusters, &guests, &first_rows)
        .into_par_iter()
        .map(|(c, guests, first)| encoder.encode(&c.centroid, *first..first + c.rows.len(), guests))
        .unzip();
    let table = clusters
        .iter()
        .zip(&guests)
        .zip(&codes)
        .flat_map(|((c, guests), block)| [c.rows.len() as u32, guests.len() as u32, crc32fast::hash(block)])
        .flat_map(u32::to_le_bytes)
        .collect();
    let centroids = clusters.iter().flat_map(|c| &c.centroid).flat_map(|v| v.to_le_bytes()).collect();

    let file = ContainerWriter::new(kind::VECTORS)
        .hot(layout::TAG_META, shape.to_bytes())
        .hot(layout::TAG_ROTATION, rotation.to_bytes())
        .hot(layout::TAG_CENTROIDS, centroids)
        .hot(layout::TAG_CLUSTERS, table)
        .cold(layout::TAG_CODES, codes.concat())
        .cold(layout::TAG_INT8, records.concat())
        .finish();
    Ok(BuiltVectors { file, order })
}

fn default_clusters(rows: usize) -> usize {
    ((rows as f64).sqrt() * CLUSTERS_PER_SQRT).ceil() as usize
}

fn validate(vectors: &Matrix) -> Result<()> {
    let (dim, values) = (vectors.dim, vectors.data.len());
    if dim > MAX_DIM {
        return Err(Error::invalid(format!("{dim} dimensions, the most supported is {MAX_DIM}")));
    }
    if values > 0 && (dim == 0 || values % dim != 0) {
        return Err(Error::invalid(format!("{values} values do not form rows of {dim}")));
    }
    if u32::try_from(vectors.rows()).is_err() {
        return Err(Error::invalid("too many rows for one segment"));
    }
    match (0..vectors.rows()).into_par_iter().find_first(|i| !is_unit(vectors.row(*i))) {
        Some(row) => Err(Error::invalid(format!("vector {row} is not unit length"))),
        None => Ok(()),
    }
}

/// False for NaN and infinity too.
pub fn is_unit(v: &[f32]) -> bool {
    (dot_f32(v, v) - 1.0).abs() < UNIT_TOLERANCE
}

struct ClusterEncoder<'a> {
    vectors: &'a Matrix,
    rotation: &'a Rotation,
    /// `order[row in the file] = row in vectors`.
    order: &'a [u32],
}

impl ClusterEncoder<'_> {
    /// Returns the cluster's code block and the int8 records of its own rows.
    fn encode(&self, centroid: &[f32], rows: Range<usize>, guests: &[u32]) -> (Vec<u8>, Vec<u8>) {
        let encoder = Encoder::new(self.rotation, centroid);
        let (mut codes, mut records) = (Vec::new(), Vec::new());
        let mut factors = Vec::with_capacity(rows.len() + guests.len());
        let mut encode = |row: usize| {
            let (f, residual) = encoder.encode(self.vectors.row(self.order[row] as usize), &mut codes);
            factors.push(f);
            residual
        };
        for row in rows {
            layout::write_record(row as u32, &encode(row), &mut records);
        }
        for row in guests {
            encode(*row as usize);
        }
        (layout::write_code_block(&codes, &factors, guests), records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_million_rows_stay_within_the_memory_budget() {
        // Splitting oversized clusters added up to 7% in the 200k and 1M runs.
        let clusters = default_clusters(1_000_000) as f64 * 1.07;
        let bytes_per_cluster = (256 * size_of::<f32>() + 12) as f64;
        assert!(clusters * bytes_per_cluster < 3e6);
    }
}
