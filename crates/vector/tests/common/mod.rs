//! Synthetic data and helpers shared by the integration tests.
#![allow(dead_code)] // Each test binary uses a different subset.

use std::ops::Range;
use std::sync::{Mutex, Once};

use async_trait::async_trait;
use bytes::Bytes;
use coldseek_core::{BlobReader, FileRef, MemBlobs, ScoredRow};
use coldseek_vector::{BuildParams, BuiltVectors, Matrix, SearchParams, VectorHits, VectorIndex, build, exact};
use rand::{Rng, SeedableRng, rngs::StdRng};
use rayon::prelude::*;
use roaring::RoaringBitmap;

pub const KEY: &str = "segment/vectors";

/// The machine is shared, so tests never use every core.
pub fn limit_threads() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        rayon::ThreadPoolBuilder::new().num_threads(8).build_global().ok();
    });
}

fn gaussian(rng: &mut StdRng) -> f32 {
    // Box-Muller, which avoids a dependency for one function.
    let radius = (-2.0 * (1.0 - rng.random::<f64>()).ln()).sqrt();
    (radius * (std::f64::consts::TAU * rng.random::<f64>()).cos()) as f32
}

fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= norm);
}

/// Topics of very different sizes and spreads, the way text embeddings look.
///
/// Per-dimension variance falls as 1/i, which gives about 20 effective
/// dimensions out of 256. Queries are fresh draws, never stored rows.
pub struct Topics {
    dim: usize,
    centers: Vec<Vec<f32>>,
    spread: Vec<f32>,
    /// Cumulative topic weights, Zipf-like.
    weights: Vec<f64>,
}

impl Topics {
    pub fn new(count: usize, dim: usize, seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed);
        let centers =
            (0..count).map(|_| (0..dim).map(|i| gaussian(&mut rng) / ((i + 1) as f32).sqrt()).collect()).collect();
        let spread = (0..count).map(|_| rng.random_range(0.4..1.0)).collect();
        let mut total = 0.0;
        let weights = (0..count)
            .map(|i| {
                total += 1.0 / ((i + 10) as f64).sqrt();
                total
            })
            .collect();
        Self { dim, centers, spread, weights }
    }

    pub fn sample(&self, rows: usize, seed: u64) -> Matrix {
        let total = self.weights.last().copied().unwrap_or(0.0);
        let mut data = vec![0.0; rows * self.dim];
        data.par_chunks_mut(self.dim).enumerate().for_each(|(row, out)| {
            let mut rng = StdRng::seed_from_u64(seed ^ (row as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let pick = rng.random::<f64>() * total;
            let topic = self.weights.partition_point(|w| *w < pick).min(self.centers.len() - 1);
            for (i, x) in out.iter_mut().enumerate() {
                let noise = gaussian(&mut rng) / ((i + 1) as f32).sqrt();
                *x = self.centers[topic][i] + self.spread[topic] * noise;
            }
            normalize(out);
        });
        Matrix { dim: self.dim, data }
    }
}

/// Isotropic unit vectors. Fine for edge cases, unrepresentative for recall.
pub fn random_matrix(rows: usize, dim: usize, seed: u64) -> Matrix {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut data: Vec<f32> = (0..rows * dim).map(|_| gaussian(&mut rng)).collect();
    data.chunks_mut(dim.max(1)).for_each(normalize);
    Matrix { dim, data }
}

pub fn file_ref(built: &BuiltVectors) -> FileRef {
    FileRef { key: KEY.into(), len: built.file.bytes.len() as u64, hot_len: built.file.hot_len }
}

pub fn store(built: &BuiltVectors) -> MemBlobs {
    let blobs = MemBlobs::default();
    blobs.insert(KEY, built.file.bytes.clone());
    blobs
}

pub struct Fixture {
    pub vectors: Matrix,
    pub built: BuiltVectors,
    pub blobs: MemBlobs,
    pub index: VectorIndex,
}

impl Fixture {
    pub async fn new(vectors: Matrix, params: &BuildParams) -> Self {
        limit_threads();
        let built = build(&vectors, params).unwrap();
        let blobs = store(&built);
        let index = VectorIndex::open(&blobs, &file_ref(&built)).await.unwrap();
        Self { vectors, built, blobs, index }
    }

    pub async fn search(&self, query: &[f32], params: &SearchParams, allow: Option<&RoaringBitmap>) -> VectorHits {
        self.index.search(&self.blobs, &self.blobs, query, params, allow).await.unwrap()
    }

    /// Ground truth in the numbering of the file.
    pub fn exact(&self, query: &[f32], k: usize, allow: Option<&RoaringBitmap>) -> Vec<ScoredRow> {
        let mut new_row = vec![0u32; self.built.order.len()];
        for (new, old) in self.built.order.iter().enumerate() {
            new_row[*old as usize] = new as u32;
        }
        let allow_old: Option<RoaringBitmap> =
            allow.map(|a| a.iter().map(|new| self.built.order[new as usize]).collect());
        let mut hits = exact(&self.vectors, query, k, allow_old.as_ref());
        for h in &mut hits {
            h.row = new_row[h.row as usize];
        }
        hits
    }
}

/// Share of the true top k that was found.
pub fn recall(found: &[ScoredRow], truth: &[ScoredRow]) -> f64 {
    if truth.is_empty() {
        return 1.0;
    }
    let hit = truth.iter().filter(|t| found.iter().any(|f| f.row == t.row)).count();
    hit as f64 / truth.len() as f64
}

pub async fn reopen(bytes: Vec<u8>, reference: &FileRef) -> (MemBlobs, coldseek_core::Result<VectorIndex>) {
    let blobs = MemBlobs::default();
    blobs.insert(KEY, bytes.into());
    let index = VectorIndex::open(&blobs as &dyn BlobReader, reference).await;
    (blobs, index)
}

/// Remembers which ranges each query asked for.
pub struct Recorder<'a> {
    blobs: &'a MemBlobs,
    seen: Mutex<Vec<Vec<Range<u64>>>>,
}

impl<'a> Recorder<'a> {
    pub fn new(blobs: &'a MemBlobs) -> Self {
        Self { blobs, seen: Mutex::default() }
    }

    pub fn queries(&self) -> Vec<Vec<Range<u64>>> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl BlobReader for Recorder<'_> {
    async fn read_ranges(&self, key: &str, ranges: &[Range<u64>]) -> coldseek_core::Result<Vec<Bytes>> {
        self.seen.lock().unwrap().push(ranges.to_vec());
        self.blobs.read_ranges(key, ranges).await
    }
}

/// `(requests, KB)` per query if ranges at most `gap` bytes apart were fetched together.
pub fn merged(queries: &[Vec<Range<u64>>], gap: u64) -> (f64, f64) {
    let (mut requests, mut bytes) = (0u64, 0u64);
    for ranges in queries {
        let mut sorted = ranges.clone();
        sorted.sort_by_key(|r| r.start);
        let mut end = None;
        for r in sorted {
            match end.filter(|e| r.start <= e + gap) {
                Some(e) => bytes += r.end - e,
                None => (requests, bytes) = (requests + 1, bytes + r.end - r.start),
            }
            end = Some(r.end);
        }
    }
    let n = queries.len() as f64;
    (requests as f64 / n, bytes as f64 / 1024.0 / n)
}
