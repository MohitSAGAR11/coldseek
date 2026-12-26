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
const ROWS_PER_TOPIC: usize = 200;

struct Setup {
    fixture: Fixture,
    queries: Matrix,
}

impl Setup {
    async fn new(rows: usize, queries: usize, params: &BuildParams) -> Self {
        common::limit_threads();
        let topics = Topics::new(rows / ROWS_PER_TOPIC, DIM, 11);
        let queries = topics.sample(queries, 13);
        Self { fixture: Fixture::new(topics.sample(rows, 12), params).await, queries }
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

fn one_percent(rows: u32) -> RoaringBitmap {
    (0..rows).filter(|r| r.wrapping_mul(2_654_435_761) >> 16 & 0xffff < 655).collect()
}

const DEFAULTS: SearchParams = SearchParams { k: K, probes: 32, rerank: 10 };

#[tokio::test]
async fn recall_at_ten_is_high_with_and_without_a_filter() {
    let s = Setup::new(20_000, 200, &BuildParams::default()).await;
    let plain = measure(&s, &s.truth(None), &DEFAULTS, None).await;
    print_row("20k, probes 32", &plain);

    let allow = one_percent(20_000);
    let filtered = measure(&s, &s.truth(Some(&allow)), &DEFAULTS, Some(&allow)).await;
    print_row(&format!("20k, {} rows permitted", allow.len()), &filtered);

    assert!(plain.recall >= 0.95, "{plain:?}");
    assert!(filtered.recall >= 0.90, "{filtered:?}");
}

/// Recall lost to int8 rounding alone, with every row read and reranked.
#[tokio::test]
async fn int8_reranking_barely_limits_recall() {
    let s = Setup::new(10_000, 100, &BuildParams::default()).await;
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
    let rows = 200_000;
    let start = Instant::now();
    let s = Setup::new(rows, 300, &BuildParams::default()).await;
    let f = &s.fixture;
    println!(
        "{rows} rows x {DIM}: build {:.1} s, {} centroids, file {:.1} MB, hot {:.2} MB, in memory {:.2} MB",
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
    for probes in [4, 8, 16, 32, 64, 128] {
        print_row(&format!("probes {probes}"), &measure(&s, &truth, &SearchParams { probes, ..DEFAULTS }, None).await);
    }
    for rerank in [2, 5, 20, 40] {
        print_row(
            &format!("probes 32, rerank {rerank}"),
            &measure(&s, &truth, &SearchParams { rerank, ..DEFAULTS }, None).await,
        );
    }
    let all = SearchParams { k: K, probes: usize::MAX, rerank: 10 };
    print_row("every cluster, rerank 10", &measure(&s, &truth, &all, None).await);
    let ceiling = SearchParams { rerank: 1000, ..all };
    print_row("every cluster, rerank 1000", &measure(&s, &truth, &ceiling, None).await);

    print_requests(&s).await;

    let allow = one_percent(rows as u32);
    let truth = s.truth(Some(&allow));
    for probes in [16, 32, 64, 128] {
        let p = SearchParams { probes, ..DEFAULTS };
        print_row(&format!("1% filter, probes {probes}"), &measure(&s, &truth, &p, Some(&allow)).await);
    }
}
