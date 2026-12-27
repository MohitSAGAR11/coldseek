//! IVF index with 2-bit RaBitQ codes and int8 reranking. Vectors are unit length.
//!
//! Building groups similar rows into clusters. Each row is stored as a 2-bit code,
//! cheap to read and scan, in the two clusters where a query is most likely to look
//! for it, and once as int8 values, accurate enough to rank by. A search reads the
//! codes of a few clusters, then the int8 values of the rows that look best: two
//! round trips, whatever the size of the index.
//!
//! Similar clusters are neighbours in the file, and so are similar rows within a
//! cluster, so that a storage request can cover several at once.

mod arrange;
mod builder;
mod index;
mod kmeans;
mod layout;
mod rabitq;
mod rotation;
mod simd;
mod spill;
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
    /// `None` picks from the row count, near 2.5 * sqrt(rows). Splitting oversized
    /// clusters can add a few more than asked for.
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
    /// Clusters to read, not counting those a filter rules out. 0 counts as 1.
    /// Filters call for more: see the table printed by tests/recall.rs.
    pub probes: usize,
    /// Most rows to rerank with int8 values, but always at least 2 * k. Rows that very
    /// likely miss the top k are left out.
    pub rerank: usize,
}

#[derive(Debug, Clone, Default)]
pub struct VectorHits {
    /// Fewer than k when the probed clusters hold fewer permitted rows.
    pub hits: Vec<ScoredRow>,
    /// Codes scored. Rows with both codes in the probed clusters count twice.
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
