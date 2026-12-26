//! IVF index with 1-bit RaBitQ codes and int8 reranking. Vectors are unit length.
//!
//! Building groups similar rows into clusters and stores each row twice: as a
//! 1-bit code, cheap to read and scan, and as int8 values, accurate enough to
//! rank by. A search reads the codes of a few clusters, then the int8 values of
//! the rows that look best: two round trips, whatever the size of the index.

mod builder;
mod index;
mod kmeans;
mod layout;
mod rabitq;
mod rotation;
mod simd;
mod topk;

use coldseek_core::{BuiltFile, ScoredRow};
use roaring::RoaringBitmap;

pub use builder::build;
pub use index::VectorIndex;
pub use layout::MAX_DIM;

/// Row-major matrix of unit vectors, in one allocation.
#[derive(Debug, Clone, Default)]
pub struct Matrix {
    pub dim: usize,
    pub data: Vec<f32>,
}

impl Matrix {
    pub fn rows(&self) -> usize {
        self.data.len().checked_div(self.dim).unwrap_or(0)
    }
    pub fn row(&self, i: usize) -> &[f32] {
        &self.data[i * self.dim..(i + 1) * self.dim]
    }
}

#[derive(Debug, Clone)]
pub struct BuildParams {
    /// `None` picks from the row count, near sqrt(rows).
    pub clusters: Option<usize>,
    pub iterations: usize,
    pub seed: u64,
}

impl Default for BuildParams {
    fn default() -> Self {
        Self { clusters: None, iterations: 12, seed: 42 }
    }
}

pub struct BuiltVectors {
    pub file: BuiltFile,
    /// `order[new_row] = input row`. Rows are grouped by cluster, and the other
    /// segment files must be written in this order.
    pub order: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct SearchParams {
    pub k: usize,
    pub probes: usize,
    /// Candidates kept from the code scan for int8 reranking, as a multiple of k.
    pub rerank: usize,
}

#[derive(Debug, Clone, Default)]
pub struct VectorHits {
    pub hits: Vec<ScoredRow>,
    pub scanned: u64,
}

/// Dot product, using SIMD when the CPU has it. Panics if the lengths differ.
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    simd::dot_f32(a, b)
}

/// Brute force. The ground truth every recall number is measured against.
pub fn exact(vectors: &Matrix, query: &[f32], k: usize, allow: Option<&RoaringBitmap>) -> Vec<ScoredRow> {
    let mut best = topk::TopK::new(k);
    for i in 0..vectors.rows() {
        let row = i as u32;
        if allow.is_none_or(|a| a.contains(row)) {
            best.push(ScoredRow { row, score: dot(vectors.row(i), query) });
        }
    }
    best.into_sorted()
}
