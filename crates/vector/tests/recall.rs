//! Recall against brute force on clustered data, with the bytes each query costs.
//!
//! The large run is ignored by default. To print its table:
//! `cargo test -p coldseek-vector --release --test recall -- --ignored --nocapture`

mod common;

use std::ops::Range;
use std::sync::Mutex;
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use coldseek_core::{BlobReader, MemBlobs, ScoredRow};
use coldseek_vector::{BuildParams, Matrix, SearchParams, exact};
use common::{Fixture, Topics, recall, store};
use rayon::prelude::*;
use roaring::RoaringBitmap;

const DIM: usize = 256;
const K: usize = 10;
/// With 200 rows per topic there are fewer topics than clusters, so k-means can
/// find each one. With 50 there are more, every cluster mixes several, and the
/// neighbours of a query are spread out. Real text should fall between the two.
const EASY: usize = 200;
const HARD: usize = 50;

struct Setup {
    fixture: Fixture,
    queries: Matrix,
}

impl Setup {
    async fn new(rows: usize, rows_per_topic: usize, queries: usize) -> Self {
        common::limit_threads();
        let topics = Topics::new(rows / rows_per_topic, DIM, 11);
        let queries = topics.sample(queries, 13);
        Self { fixture: Fixture::new(topics.sample(rows, 12), &BuildParams::default()).await, queries }
    }

    fn truth(&self, allow: Option<&RoaringBitmap>) -> Vec<Vec<ScoredRow>> {
        (0..self.queries.rows()).into_par_iter().map(|q| self.fixture.exact(self.queries.row(q), K, allow)).collect()
    }
}

/// Averages per query.
#[derive(Debug, Default)]
struct Measured {
    recall: f64,
    worst: f64,
    code_kb: f64,
    rerank_kb: f64,
    scanned: f64,
    /// Time in `search` with data already in memory, so CPU only.
    cpu_us: f64,
}

async fn measure(s: &Setup, truth: &[Vec<ScoredRow>], p: &SearchParams, allow: Option<&RoaringBitmap>) -> Measured {
    let (codes, rerank) = (store(&s.fixture.built), store(&s.fixture.built));
    let n = truth.len() as f64;
    let mut m = Measured { worst: 1.0, ..Measured::default() };
    for (q, truth) in truth.iter().enumerate() {
        let start = Instant::now();
        let out = s.fixture.index.search(&codes, &rerank, s.queries.row(q), p, allow).await.unwrap();
        m.cpu_us += start.elapsed().as_secs_f64() * 1e6 / n;
        let found = recall(&out.hits, truth);
        m.recall += found / n;
        m.worst = m.worst.min(found);
        m.scanned += out.scanned as f64 / n;
    }
    let kb = |calls: Vec<(String, u64)>| calls.iter().map(|c| c.1 as f64).sum::<f64>() / 1024.0 / n;
    (m.code_kb, m.rerank_kb) = (kb(codes.calls()), kb(rerank.calls()));
    m
}

fn print_row(label: &str, m: &Measured) {
    println!(
        "{label:<28} recall {:.4}  worst {:.1}  codes {:7.1} KB  rerank {:6.1} KB  scanned {:7.0}  cpu {:6.0} us",
        m.recall, m.worst, m.code_kb, m.rerank_kb, m.scanned, m.cpu_us
    );
}

/// A scattered `percent` of the rows, unrelated to their vectors.
fn permitted(rows: u32, percent: u32) -> RoaringBitmap {
    (0..rows).filter(|r| (r.wrapping_mul(2_654_435_761) >> 16) * 100 < percent << 16).collect()
}

const DEFAULTS: SearchParams = SearchParams { k: K, probes: 32, rerank: 10 };

#[tokio::test]
async fn recall_at_ten_is_high_with_and_without_a_filter() {
    for (name, rows_per_topic) in [("easy", EASY), ("hard", HARD)] {
        let s = Setup::new(20_000, rows_per_topic, 200).await;
        let plain = measure(&s, &s.truth(None), &DEFAULTS, None).await;
        print_row(&format!("20k {name}, probes 32"), &plain);
        assert!(plain.recall >= 0.95, "{name}: {plain:?}");

        // Neighbours that pass a filter are farther away, so more clusters must be probed.
        let allow = permitted(20_000, 1);
        let truth = s.truth(Some(&allow));
        print_row(&format!("20k {name}, 1% filter, 32"), &measure(&s, &truth, &DEFAULTS, Some(&allow)).await);
        let wider = SearchParams { probes: 64, ..DEFAULTS };
        let filtered = measure(&s, &truth, &wider, Some(&allow)).await;
        print_row(&format!("20k {name}, 1% filter, 64"), &filtered);
        assert!(filtered.recall >= 0.90, "{name}: {filtered:?}");
    }
}

/// Recall lost to int8 rounding alone, with every row read and reranked.
#[tokio::test]
async fn int8_reranking_barely_limits_recall() {
    let s = Setup::new(10_000, EASY, 100).await;
    let everything = SearchParams { k: K, probes: usize::MAX, rerank: usize::MAX };
    let ceiling = measure(&s, &s.truth(None), &everything, None).await;
    print_row("10k, everything reranked", &ceiling);
    assert!(ceiling.recall >= 0.98, "{ceiling:?}");
}

/// Remembers which ranges each query asked for.
struct Recorder<'a> {
    blobs: &'a MemBlobs,
    seen: Mutex<Vec<Vec<Range<u64>>>>,
}

#[async_trait]
impl BlobReader for Recorder<'_> {
    async fn read_ranges(&self, key: &str, ranges: &[Range<u64>]) -> coldseek_core::Result<Vec<Bytes>> {
        self.seen.lock().unwrap().push(ranges.to_vec());
        self.blobs.read_ranges(key, ranges).await
    }
}

/// `(requests, KB)` per query if ranges at most `gap` bytes apart were fetched together.
fn merged(queries: &[Vec<Range<u64>>], gap: u64) -> (f64, f64) {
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

async fn print_requests(s: &Setup) {
    let recorder = || Recorder { blobs: &s.fixture.blobs, seen: Mutex::default() };
    let (codes, rerank) = (recorder(), recorder());
    for q in 0..s.queries.rows() {
        s.fixture.index.search(&codes, &rerank, s.queries.row(q), &DEFAULTS, None).await.unwrap();
    }
    let (codes, rerank) = (codes.seen.into_inner().unwrap(), rerank.seen.into_inner().unwrap());
    for gap_kb in [0, 4, 16, 64, 256, 1024] {
        let ((cr, ck), (rr, rk)) = (merged(&codes, gap_kb << 10), merged(&rerank, gap_kb << 10));
        println!(
            "merge gaps up to {gap_kb:4} KB: codes {cr:5.1} requests {ck:7.1} KB, rerank {rr:5.1} requests {rk:8.1} KB"
        );
    }
}

#[tokio::test]
#[ignore = "slow: 200k rows, run in release mode"]
async fn sweep_200k() {
    for (name, rows_per_topic) in [("easy", EASY), ("hard", HARD)] {
        println!("\n200k rows x {DIM}, {name}: {rows_per_topic} rows per topic");
        sweep(200_000, rows_per_topic).await;
    }
}

async fn sweep(rows: usize, rows_per_topic: usize) {
    let start = Instant::now();
    let s = Setup::new(rows, rows_per_topic, 300).await;
    let f = &s.fixture;
    println!(
        "build {:.1} s, {} centroids, file {:.1} MB, hot {:.2} MB, in memory {:.2} MB",
        start.elapsed().as_secs_f64(),
        f.index.clusters(),
        f.built.file.bytes.len() as f64 / 1e6,
        f.built.file.hot_len as f64 / 1e6,
        f.index.memory_bytes() as f64 / 1e6,
    );
    let start = Instant::now();
    exact(&f.vectors, s.queries.row(0), K, None);
    println!("brute force: {:.0} us per query on one thread", start.elapsed().as_secs_f64() * 1e6);

    let truth = s.truth(None);
    for probes in [8, 16, 32, 64, 128] {
        let p = SearchParams { probes, ..DEFAULTS };
        print_row(&format!("probes {probes}"), &measure(&s, &truth, &p, None).await);
    }
    for rerank in [2, 5, 20] {
        let p = SearchParams { rerank, ..DEFAULTS };
        print_row(&format!("probes 32, rerank {rerank}"), &measure(&s, &truth, &p, None).await);
    }
    let everything = SearchParams { k: K, probes: usize::MAX, rerank: 1000 };
    print_row("every cluster, rerank 1000", &measure(&s, &truth, &everything, None).await);
    print_requests(&s).await;

    for percent in [10, 1] {
        let allow = permitted(rows as u32, percent);
        let truth = s.truth(Some(&allow));
        for probes in [32, 64, 128, 256] {
            let p = SearchParams { probes, ..DEFAULTS };
            print_row(&format!("{percent}% filter, probes {probes}"), &measure(&s, &truth, &p, Some(&allow)).await);
        }
    }
}
