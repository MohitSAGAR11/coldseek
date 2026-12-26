//! Behaviour of build, open and search through the public API.

mod common;

use coldseek_core::{Error, ScoredRow};
use coldseek_vector::{BuildParams, Matrix, SearchParams, VectorIndex, build, dot, exact};
use common::{Fixture, Topics, file_ref, random_matrix, store};
use roaring::RoaringBitmap;

fn params(k: usize, probes: usize, rerank: usize) -> SearchParams {
    SearchParams { k, probes, rerank }
}

async fn topics(rows: usize, dim: usize) -> Fixture {
    Fixture::new(Topics::new(12, dim, 5).sample(rows, 6), &BuildParams::default()).await
}

fn assert_ordered(hits: &[ScoredRow]) {
    assert!(hits.windows(2).all(|w| ScoredRow::best_first(&w[0], &w[1]).is_lt()), "not best first: {hits:?}");
}

#[tokio::test]
async fn order_is_a_permutation_of_the_input_rows() {
    let f = topics(1_500, 32).await;
    let mut seen = f.built.order.clone();
    seen.sort_unstable();
    assert_eq!(seen, (0..1_500).collect::<Vec<u32>>());
}

#[tokio::test]
async fn open_reads_only_the_hot_region() {
    let f = topics(1_000, 32).await;
    assert_eq!(f.blobs.calls(), vec![(common::KEY.to_string(), f.built.file.hot_len)]);
}

#[tokio::test]
async fn search_makes_exactly_two_reads() {
    let f = topics(2_000, 32).await;
    let (codes, rerank) = (store(&f.built), store(&f.built));
    let hits = f.index.search(&codes, &rerank, f.vectors.row(3), &params(10, 4, 5), None).await.unwrap();
    assert_eq!(hits.hits.len(), 10);
    assert_eq!((codes.calls().len(), rerank.calls().len()), (1, 1));
    assert!(codes.calls()[0].1 < f.built.file.bytes.len() as u64 / 2, "four probes should not read most of the file");
}

#[tokio::test]
async fn searches_can_run_on_a_multithreaded_server() {
    fn assert_send<T: Send>(t: T) -> T {
        t
    }
    let f = topics(300, 32).await;
    let p = params(5, 2, 2);
    let out = assert_send(f.index.search(&f.blobs, &f.blobs, f.vectors.row(0), &p, None)).await.unwrap();
    assert_eq!(out.hits.len(), 5);
    assert_send(VectorIndex::open(&f.blobs, &file_ref(&f.built))).await.unwrap();
}

#[tokio::test]
async fn no_read_happens_when_nothing_is_permitted() {
    let f = topics(500, 32).await;
    let (codes, rerank) = (store(&f.built), store(&f.built));
    let empty = RoaringBitmap::new();
    let out = f.index.search(&codes, &rerank, f.vectors.row(0), &params(10, 4, 5), Some(&empty)).await.unwrap();
    assert!(out.hits.is_empty());
    assert_eq!(out.scanned, 0);
    assert!(codes.calls().is_empty() && rerank.calls().is_empty());
}

#[tokio::test]
async fn scores_are_the_dot_products_of_the_returned_rows() {
    let f = topics(2_000, 48).await;
    let query = f.vectors.row(77);
    let out = f.search(query, &params(20, 8, 10), None).await;
    assert_ordered(&out.hits);
    for hit in &out.hits {
        let truth = dot(query, f.vectors.row(f.built.order[hit.row as usize] as usize));
        assert!((truth - hit.score).abs() < 5e-3, "row {} scored {}, truth {truth}", hit.row, hit.score);
    }
    assert_eq!(f.built.order[out.hits[0].row as usize], 77, "a stored vector is its own nearest neighbour");
}

#[tokio::test]
async fn probing_everything_with_full_rerank_matches_brute_force() {
    let f = topics(600, 64).await;
    for q in [0, 100, 599] {
        let query = f.vectors.row(q);
        let found = f.search(query, &params(10, usize::MAX, usize::MAX), None).await;
        let truth = f.exact(query, 10, None);
        assert_eq!(found.scanned, 600);
        // int8 rounding may swap near-ties, so compare scores by rank.
        for (a, b) in found.hits.iter().zip(&truth) {
            assert!((a.score - b.score).abs() < 5e-3, "{a:?} against {b:?}");
        }
    }
}

#[tokio::test]
async fn only_permitted_rows_are_returned() {
    let f = topics(2_000, 32).await;
    let allow: RoaringBitmap = (0..2_000).filter(|r| r % 7 == 3).collect();
    let out = f.search(f.vectors.row(9), &params(10, 8, 4), Some(&allow)).await;
    assert_eq!(out.hits.len(), 10);
    assert!(out.hits.iter().all(|h| allow.contains(h.row)));
    assert_ordered(&out.hits);
}

#[tokio::test]
async fn clusters_without_permitted_rows_do_not_use_up_probes() {
    let f = topics(3_000, 32).await;
    // The three rows farthest from the query, so they sit in the last clusters anyone would probe.
    let query = f.vectors.row(0);
    let ranked = f.exact(query, 3_000, None);
    let allow: RoaringBitmap = ranked[2_997..].iter().map(|h| h.row).collect();
    let out = f.search(query, &params(3, 3, 1), Some(&allow)).await;
    assert_eq!(out.hits.iter().map(|h| h.row).collect::<RoaringBitmap>(), allow);
}

#[tokio::test]
async fn edge_cases_return_what_exists() {
    let none = Fixture::new(Matrix { dim: 16, data: vec![] }, &BuildParams::default()).await;
    assert!(none.built.order.is_empty());
    let out = none.search(&[0.25; 16], &params(5, 3, 3), None).await;
    assert!(out.hits.is_empty());

    let one = Fixture::new(random_matrix(1, 16, 1), &BuildParams::default()).await;
    let out = one.search(one.vectors.row(0), &params(5, 3, 3), None).await;
    assert_eq!(out.hits.len(), 1);
    assert!((out.hits[0].score - 1.0).abs() < 1e-2);

    let few = BuildParams { clusters: Some(50), ..BuildParams::default() };
    let few = Fixture::new(random_matrix(7, 16, 2), &few).await;
    let out = few.search(few.vectors.row(4), &params(100, 100, 3), None).await;
    assert_eq!(out.hits.len(), 7, "k is larger than the row count");

    let out = few.search(few.vectors.row(4), &params(0, 100, 3), None).await;
    assert!(out.hits.is_empty(), "k = 0 asks for nothing");
}

#[tokio::test]
async fn duplicate_vectors_all_score_the_same() {
    let base = random_matrix(1, 40, 3);
    let data = base.data.iter().copied().cycle().take(40 * 900).collect();
    let f = Fixture::new(Matrix { dim: 40, data }, &BuildParams::default()).await;
    let out = f.search(base.row(0), &params(30, usize::MAX, 2), None).await;
    let distinct: RoaringBitmap = out.hits.iter().map(|h| h.row).collect();
    assert_eq!((out.hits.len(), distinct.len()), (30, 30));
    assert!(out.hits.iter().all(|h| (h.score - 1.0).abs() < 1e-5), "{:?}", out.hits);
}

#[tokio::test]
async fn unusable_input_is_rejected() {
    let f = topics(300, 32).await;
    let search = async |q: &[f32]| f.index.search(&f.blobs, &f.blobs, q, &params(5, 2, 2), None).await;
    assert!(matches!(search(&[0.1; 31]).await, Err(Error::InvalidInput(_))));
    assert!(matches!(search(&[f32::NAN; 32]).await, Err(Error::InvalidInput(_))));

    let bad = |m: Matrix| build(&m, &BuildParams::default()).err();
    assert!(matches!(bad(Matrix { dim: 8, data: vec![0.1; 12] }), Some(Error::InvalidInput(_))));
    assert!(matches!(bad(Matrix { dim: 0, data: vec![0.1; 12] }), Some(Error::InvalidInput(_))));
    assert!(matches!(bad(Matrix { dim: 2, data: vec![f32::INFINITY, 0.0] }), Some(Error::InvalidInput(_))));
}

#[test]
fn builds_are_identical_for_any_thread_count() {
    let vectors = Topics::new(20, 64, 1).sample(4_000, 2);
    let with_threads = |n| {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(n).build().unwrap();
        pool.install(|| build(&vectors, &BuildParams::default()).unwrap())
    };
    let (one, eight) = (with_threads(1), with_threads(8));
    assert_eq!(one.order, eight.order);
    assert_eq!(one.file.bytes, eight.file.bytes);

    let other = build(&vectors, &BuildParams { seed: 7, ..BuildParams::default() }).unwrap();
    assert_ne!(one.file.bytes, other.file.bytes, "the seed must matter");
}

#[tokio::test]
async fn awkward_dimensions_round_trip() {
    for dim in [1, 3, 63, 64, 65, 100, 320, 768] {
        let f = Fixture::new(random_matrix(120, dim, dim as u64), &BuildParams::default()).await;
        let query = f.vectors.row(11);
        let out = f.search(query, &params(5, usize::MAX, usize::MAX), None).await;
        assert_eq!(out.hits.len(), 5, "dim {dim}");
        assert!((out.hits[0].score - 1.0).abs() < 1e-2, "dim {dim}: {:?}", out.hits[0]);
    }
}

#[tokio::test]
async fn memory_estimate_covers_the_centroids_and_little_else() {
    let f = topics(5_000, 256).await;
    let hot = f.built.file.hot_len as usize;
    let used = f.index.memory_bytes();
    assert!(used >= hot / 2 && used < hot * 2 + 16_384, "{used} bytes for a hot region of {hot}");
}

#[test]
fn exact_ranks_by_dot_product_and_honours_the_filter() {
    let m = Matrix { dim: 2, data: vec![1.0, 0.0, 0.0, 1.0, 0.6, 0.8, 1.0, 0.0] };
    let rows = |hits: Vec<ScoredRow>| hits.iter().map(|h| h.row).collect::<Vec<_>>();
    assert_eq!(rows(exact(&m, &[1.0, 0.0], 10, None)), vec![0, 3, 2, 1]);
    assert_eq!(rows(exact(&m, &[1.0, 0.0], 2, None)), vec![0, 3]);
    let allow = RoaringBitmap::from_iter([1, 2, 900]);
    assert_eq!(rows(exact(&m, &[1.0, 0.0], 2, Some(&allow))), vec![2, 1]);
    assert!(exact(&m, &[1.0, 0.0], 0, None).is_empty());
}

#[tokio::test]
async fn an_index_reopened_from_the_same_bytes_gives_the_same_hits() {
    let f = topics(1_000, 32).await;
    let again = VectorIndex::open(&f.blobs, &file_ref(&f.built)).await.unwrap();
    let p = params(10, 5, 5);
    let a = f.search(f.vectors.row(1), &p, None).await;
    let b = again.search(&f.blobs, &f.blobs, f.vectors.row(1), &p, None).await.unwrap();
    assert_eq!(a.hits, b.hits);
}
