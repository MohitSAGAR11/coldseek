//! Recall and cost on real embeddings, which behave differently from the synthetic
//! ones in tests/recall.rs. Needs files that `coldseek-bench embed` writes:
//!
//! ```text
//! VECTORS=papers-1m.f32 QUERIES=papers-1m.queries.f32 \
//!   cargo test --release -p coldseek-vector --test real -- --ignored --nocapture
//! ```
//!
//! Settings are tuned on the even queries, and HALF=odd reports on the others. These
//! take comma-separated lists:
//!
//! - PROBES and RERANK, as in `SearchParams`
//! - GAP_KB: count requests as if ranges this close were fetched together
//! - ALLOW: files of permitted input rows, as little-endian u32
//!
//! ASK is the k passed to search, 60 for hybrid queries. Recall is that of the first
//! TOP results.

mod common;

use std::env::var;
use std::io::Read;
use std::time::Instant;

use coldseek_core::{MemBlobs, ScoredRow};
use coldseek_vector::{BuildParams, Matrix, SearchParams, VectorIndex, build, exact};
use common::{Recorder, file_ref, merged, recall};
use rayon::prelude::*;
use roaring::RoaringBitmap;

/// Format in crates/bench/src/vecfile.rs: a 64-byte header, then f32 rows.
fn read_vectors(path: &str) -> Matrix {
    let mut file = std::fs::File::open(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut header = [0u8; 64];
    file.read_exact(&mut header).unwrap();
    assert_eq!(&header[..8], b"CSEKVEC1", "{path} is not a vector file");
    let dim = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let rows = u64::from_le_bytes(header[16..24].try_into().unwrap()) as usize;
    let mut data = Vec::with_capacity(rows * dim);
    // In pieces, because a million vectors take 1 GB as bytes and 1 GB as floats.
    let mut piece = vec![0u8; dim * size_of::<f32>() * 4096];
    while data.len() < rows * dim {
        let bytes = piece.len().min((rows * dim - data.len()) * size_of::<f32>());
        file.read_exact(&mut piece[..bytes]).unwrap();
        data.extend(piece[..bytes].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
    }
    Matrix { dim, data }
}

fn numbers(name: &str, default: &str) -> Vec<usize> {
    var(name).unwrap_or(default.into()).split(',').map(|x| x.trim().parse().unwrap()).collect()
}

struct Setup {
    vectors: Matrix,
    queries: Vec<Vec<f32>>,
    /// `position[input row] = row in the file`.
    position: Vec<u32>,
    blobs: MemBlobs,
    index: VectorIndex,
}

impl Setup {
    async fn new() -> Self {
        let vectors = read_vectors(&var("VECTORS").expect("set VECTORS"));
        let all = read_vectors(&var("QUERIES").expect("set QUERIES"));
        let half = usize::from(var("HALF").is_ok_and(|h| h == "odd"));
        let queries = (half..all.rows()).step_by(2).map(|q| all.row(q).to_vec()).collect();

        let start = Instant::now();
        let built = build(&vectors, &BuildParams::default()).unwrap();
        let seconds = start.elapsed().as_secs_f64();
        let mut position = vec![0u32; built.order.len()];
        (0u32..).zip(&built.order).for_each(|(new, old)| position[*old as usize] = new);
        let blobs = common::store(&built);
        let index = VectorIndex::open(&blobs, &file_ref(&built)).await.unwrap();
        println!(
            "{} rows, built in {seconds:.1} s, {} clusters, {:.1} MB, {:.2} MB in memory",
            vectors.rows(),
            index.clusters(),
            built.file.bytes.len() as f64 / 1e6,
            index.memory_bytes() as f64 / 1e6,
        );
        Self { vectors, queries, position, blobs, index }
    }

    /// In the numbering of the file, like the hits.
    fn truth(&self, top: usize, allow: Option<&RoaringBitmap>) -> Vec<Vec<ScoredRow>> {
        let renumber = |h: ScoredRow| ScoredRow { row: self.position[h.row as usize], ..h };
        let nearest = |q: &Vec<f32>| exact(&self.vectors, q, top, allow).into_iter().map(renumber).collect();
        self.queries.par_iter().map(nearest).collect()
    }

    /// Prints one line of recall, then one line of requests for each gap.
    async fn measure(&self, truth: &[Vec<ScoredRow>], params: &SearchParams, allow: Option<&RoaringBitmap>) {
        let (codes, records) = (Recorder::new(&self.blobs), Recorder::new(&self.blobs));
        let (mut found, mut scanned) = (0.0, 0);
        let start = Instant::now();
        for (q, truth) in self.queries.iter().zip(truth) {
            let out = self.index.search(&codes, &records, q, params, allow).await.unwrap();
            let top = out.hits.len().min(truth.len());
            found += recall(&out.hits[..top], truth);
            scanned += out.scanned;
        }
        let n = self.queries.len() as f64;
        println!(
            "probes {} rerank {}: recall {:.4}, {:.0} codes, {:.0} us",
            params.probes,
            params.rerank,
            found / n,
            scanned as f64 / n,
            start.elapsed().as_secs_f64() * 1e6 / n,
        );
        for gap in numbers("GAP_KB", "64") {
            let at = |r: &Recorder| merged(&r.queries(), gap as u64 * 1024);
            let ((cr, ck), (rr, rk)) = (at(&codes), at(&records));
            println!(
                "    gap {gap} KB: codes {cr:.1} requests {ck:.0} KB, rerank {rr:.1} requests {rk:.0} KB, \
                 total {:.1} requests {:.0} KB",
                cr + rr,
                ck + rk
            );
        }
    }
}

#[tokio::test]
#[ignore = "needs embedded papers: see the top of the file"]
async fn recall_and_cost() {
    common::limit_threads();
    let s = Setup::new().await;
    let filters = var("ALLOW").unwrap_or_default();
    for path in std::iter::once("").chain(filters.split(',').filter(|p| !p.is_empty())) {
        let input_rows: Option<RoaringBitmap> = (!path.is_empty()).then(|| {
            let bytes = std::fs::read(path).unwrap();
            bytes.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect()
        });
        println!("permitted: {}", input_rows.as_ref().map_or("every row".into(), |a| a.len().to_string()));
        let truth = s.truth(numbers("TOP", "10")[0], input_rows.as_ref());
        let allow = input_rows.map(|a| a.iter().map(|old| s.position[old as usize]).collect());
        for rerank in numbers("RERANK", "40") {
            for probes in numbers("PROBES", "32") {
                let params = SearchParams { k: numbers("ASK", "10")[0], probes, rerank };
                s.measure(&truth, &params, allow.as_ref()).await;
            }
        }
    }
}
