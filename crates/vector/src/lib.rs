//! IVF index with 1-bit RaBitQ codes and int8 reranking. Vectors are unit length.

use coldseek_core::{BlobReader, BuiltFile, FileRef, Result, ScoredRow};
use roaring::RoaringBitmap;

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

/// Deterministic for a given input and seed.
pub fn build(_vectors: &Matrix, _params: &BuildParams) -> Result<BuiltVectors> {
    todo!("worker 2")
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

/// The in-memory part of the index: centroids and cluster locations.
pub struct VectorIndex {}

impl VectorIndex {
    pub async fn open(_reader: &dyn BlobReader, _file: &FileRef) -> Result<Self> {
        todo!("worker 2")
    }
    pub fn memory_bytes(&self) -> usize {
        todo!("worker 2")
    }
    /// Exactly two `read_ranges` calls: `codes` for the probed clusters, then
    /// `rerank` for the survivors. Separate readers let the engine label them.
    /// `allow` holds permitted rows. Clusters with none are skipped without
    /// being read, and don't count towards `probes`.
    pub async fn search(
        &self,
        _codes: &dyn BlobReader,
        _rerank: &dyn BlobReader,
        _query: &[f32],
        _params: &SearchParams,
        _allow: Option<&RoaringBitmap>,
    ) -> Result<VectorHits> {
        todo!("worker 2")
    }
}

/// Dot product, using SIMD when the CPU has it.
pub fn dot(_a: &[f32], _b: &[f32]) -> f32 {
    todo!("worker 2")
}

/// Brute force. The ground truth every recall number is measured against.
pub fn exact(_vectors: &Matrix, _query: &[f32], _k: usize, _allow: Option<&RoaringBitmap>) -> Vec<ScoredRow> {
    todo!("worker 2")
}
