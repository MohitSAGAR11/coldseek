mod common;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use coldseek_core::{BlobReader, Error, service::StorageRead};
use coldseek_storage::{BlockCache, TracedReader};
use common::*;
use object_store::{ObjectStoreExt, path::Path};
use proptest::prelude::*;

const KIB: u64 = 1024;
const LEN: u64 = 4096 * KIB;

fn content() -> Bytes {
    (0..LEN).map(|i| (i * 31 + i / 251) as u8).collect::<Vec<_>>().into()
}
async fn store() -> Arc<ScriptStore> {
    let store = ScriptStore::passing();
    store.inner.put(&Path::from("seg"), content().into()).await.unwrap();
    store
}
async fn cache(max: u64) -> (Arc<ScriptStore>, BlockCache) {
    let store = store().await;
    (store.clone(), BlockCache::new(store, max))
}
fn only(reader: &TracedReader) -> StorageRead {
    let reads = reader.reads();
    assert_eq!(reads.len(), 1, "{reads:?}");
    reads[0].clone()
}
fn slow(store: &ScriptStore, delay: Duration) {
    store.set(move |op, _, _| if op == Op::Get { Act::Late(delay) } else { Act::Pass });
}

#[tokio::test(start_paused = true)]
async fn a_second_read_is_served_from_the_cache() {
    let (store, cache) = cache(LEN).await;
    let first = cache.reader(false).stage(1, "codes");
    assert_eq!(first.read_range("seg", 10..20).await.unwrap(), content().slice(10..20));
    let second = cache.reader(false);
    assert_eq!(second.read_range("seg", 10..20).await.unwrap(), content().slice(10..20));

    assert_eq!(store.count(Op::Get, "seg"), 1);
    let r = only(&first);
    assert_eq!((r.trip, r.stage.as_str(), r.key.as_str()), (1, "codes", "seg"));
    assert_eq!((r.requests, r.bytes, r.cache_hits), (1, 10, 0));
    let r = only(&second);
    assert_eq!((r.requests, r.bytes, r.cache_hits), (0, 0, 1));
}

#[tokio::test(start_paused = true)]
async fn near_ranges_share_a_request_and_the_gap_is_counted() {
    let (store, cache) = cache(LEN).await;
    let reader = cache.reader(false);
    let far = 2048 * KIB;
    let got = reader.read_ranges("seg", &[far..far + 5, 100..200, 0..90, 100..200]).await.unwrap();

    let all = content();
    assert_eq!(got[0], all.slice(far as usize..far as usize + 5));
    assert_eq!(got[1..], [all.slice(100..200), all.slice(0..90), all.slice(100..200)]);
    assert_eq!(store.count(Op::Get, "seg"), 2);
    let r = only(&reader);
    assert_eq!((r.requests, r.bytes, r.cache_hits), (2, 205, 0));
}

#[tokio::test(start_paused = true)]
async fn only_missing_ranges_are_fetched() {
    let (_, cache) = cache(LEN).await;
    cache.reader(false).read_range("seg", 0..10).await.unwrap();
    let reader = cache.reader(false);
    reader.read_ranges("seg", &[0..10, 10..30]).await.unwrap();
    let r = only(&reader);
    assert_eq!((r.requests, r.bytes, r.cache_hits), (1, 20, 1));
}

#[tokio::test(start_paused = true)]
async fn concurrent_misses_share_one_fetch() {
    let (store, cache) = cache(LEN).await;
    slow(&store, Duration::from_millis(50));
    let readers: Vec<_> = (0..10).map(|_| cache.reader(false)).collect();
    let got = futures::future::join_all(readers.iter().map(|r| r.read_range("seg", 0..100))).await;

    assert!(got.iter().all(|b| *b.as_ref().unwrap() == content().slice(0..100)));
    assert_eq!(store.count(Op::Get, "seg"), 1);
    assert_eq!(readers.iter().map(|r| only(r).bytes).sum::<u64>(), 100, "the fetch is charged once");
}

#[tokio::test(start_paused = true)]
async fn partly_overlapping_misses_fetch_each_block_once() {
    let (store, cache) = cache(LEN).await;
    slow(&store, Duration::from_millis(50));
    let (a, b) = (cache.reader(false), cache.reader(false));
    let (x, y) = tokio::join!(a.read_ranges("seg", &[0..10, 10..20]), b.read_ranges("seg", &[10..20, 20..30]));

    assert_eq!(x.unwrap()[1], y.unwrap()[0]);
    assert_eq!(only(&a).bytes + only(&b).bytes, 30);
}

#[tokio::test(start_paused = true)]
async fn a_fetch_outlives_the_query_that_started_it() {
    let (store, cache) = cache(LEN).await;
    slow(&store, Duration::from_millis(100));
    let follower = cache.reader(false);
    let leader = cache.reader(false);
    let (dropped, followed) = tokio::join!(
        biased;
        tokio::time::timeout(Duration::from_millis(10), leader.read_range("seg", 0..10)),
        follower.read_range("seg", 0..10),
    );
    assert!(dropped.is_err());
    assert_eq!(followed.unwrap(), content().slice(0..10));
    assert_eq!(store.count(Op::Get, "seg"), 1);
}

#[tokio::test(start_paused = true)]
async fn failures_are_retried_and_never_cached() {
    let (store, cache) = cache(LEN).await;
    store.set(|_, _, _| Act::FailBefore);
    assert!(matches!(cache.reader(false).read_range("seg", 0..10).await, Err(Error::Storage(_))));

    let mut failures = 1;
    store.set(move |_, _, _| {
        failures -= 1;
        if failures == 0 { Act::FailBefore } else { Act::Pass }
    });
    let reader = cache.reader(false);
    assert_eq!(reader.read_range("seg", 0..10).await.unwrap(), content().slice(0..10));
    let r = only(&reader);
    assert_eq!((r.requests, r.bytes), (2, 10), "the retry was a request too");
}

#[tokio::test(start_paused = true)]
async fn bad_reads_are_errors_never_short() {
    let (_, cache) = cache(LEN).await;
    for fresh in [false, true] {
        let r = cache.reader(fresh);
        assert!(matches!(r.read_range("nope", 0..1).await, Err(Error::NotFound(_))));
        assert!(matches!(r.read_range("seg", LEN - 5..LEN + 5).await, Err(Error::Corrupt(_))));
        assert!(r.read_range("seg", LEN + 5..LEN + 9).await.is_err());
        assert!(r.read_ranges("seg", &[0..10, LEN - 5..LEN + 5]).await.is_err());
        #[allow(clippy::reversed_empty_ranges)]
        let reversed = r.read_range("seg", 9..3).await;
        assert!(reversed.is_err());
        assert!(r.read_range("seg", 7..7).await.unwrap().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn memory_stays_within_the_bound() {
    let max = 512 * KIB;
    let (_, cache) = cache(max).await;
    let reader = cache.reader(false);
    for i in 0..60 {
        reader.read_range("seg", i * 64 * KIB..(i + 1) * 64 * KIB).await.unwrap();
        assert!(cache.bytes_used() <= max, "{} bytes", cache.bytes_used());
    }
    assert!(cache.bytes_used() > max / 2);
    reader.read_range("seg", 0..max + 1).await.expect("a block larger than the cache is still readable");
    assert!(cache.bytes_used() <= max);
}

#[tokio::test(start_paused = true)]
async fn clearing_empties_the_cache() {
    let (store, cache) = cache(LEN).await;
    for i in 0..500 {
        cache.reader(false).read_range("seg", i..i + 10).await.unwrap();
    }
    cache.clear();
    assert_eq!(cache.bytes_used(), 0);
    store.clear_log();
    cache.reader(false).read_range("seg", 0..10).await.unwrap();
    assert_eq!(store.count(Op::Get, "seg"), 1);
}

#[tokio::test(start_paused = true)]
async fn fresh_readers_ignore_and_do_not_fill_the_cache() {
    let (store, cache) = cache(LEN).await;
    cache.reader(true).read_range("seg", 0..10).await.unwrap();
    assert_eq!(cache.bytes_used(), 0);
    cache.reader(false).read_range("seg", 0..10).await.unwrap();
    let fresh = cache.reader(true);
    fresh.read_range("seg", 0..10).await.unwrap();
    assert_eq!(store.count(Op::Get, "seg"), 3);
    assert_eq!((only(&fresh).requests, only(&fresh).cache_hits), (1, 0));
}

/// Small blocks just near enough to be joined, over nearly the whole object.
fn sparse() -> Vec<std::ops::Range<u64>> {
    (0..LEN / (50 * KIB)).map(|i| i * 50 * KIB..i * 50 * KIB + 300).collect()
}

#[tokio::test(start_paused = true)]
async fn results_do_not_keep_the_gaps_between_them_in_memory() {
    for fresh in [true, false] {
        let (store, cache) = cache(LEN).await;
        let reader = cache.reader(fresh);
        let blocks = reader.read_ranges("seg", &sparse()).await.unwrap();
        assert!(store.held.most() as u64 > LEN * 9 / 10, "the ranges should have been joined");
        assert_eq!(store.held.now(), 0, "fresh: {fresh}");
        for (block, range) in blocks.iter().zip(sparse()) {
            assert_eq!(*block, content().slice(range.start as usize..range.end as usize));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn responses_in_memory_are_bounded_over_all_queries() {
    let (store, cache) = cache(LEN).await;
    slow(&store, Duration::from_millis(50));
    let queries: Vec<_> = (0..24).map(|_| cache.reader(true)).collect();
    let ranges = sparse();
    for result in futures::future::join_all(queries.iter().map(|q| q.read_ranges("seg", &ranges))).await {
        result.unwrap();
    }
    let most = store.held.most() as u64;
    assert!((16 << 20..=32 << 20).contains(&most), "{most} bytes, of {} asked for", 24 * LEN);
}

#[tokio::test(start_paused = true)]
async fn one_range_larger_than_the_memory_for_responses_is_still_readable() {
    let (store, cache) = cache(0).await;
    let size = 40 << 20;
    store.inner.put(&Path::from("huge"), vec![7u8; size].into()).await.unwrap();
    let block = cache.reader(true).read_range("huge", 0..size as u64).await.unwrap();
    assert_eq!((block.len(), block[size - 1]), (size, 7));
    assert_eq!(store.held.most(), size);
}

#[tokio::test(start_paused = true)]
async fn clones_share_a_trace_timed_from_the_start_of_the_query() {
    let (store, cache) = cache(LEN).await;
    slow(&store, Duration::from_millis(30));
    let query = cache.reader(false);
    tokio::time::sleep(Duration::from_millis(7)).await;
    let (codes, postings) = (query.stage(1, "codes"), query.stage(1, "postings"));
    let (a, b) = tokio::join!(codes.read_range("seg", 0..10), postings.read_range("seg", 1_000_000..1_000_010));
    a.unwrap();
    b.unwrap();
    query.stage(2, "rerank").read_range("seg", 2_000_000..2_000_010).await.unwrap();

    let times: Vec<_> = query.reads().iter().map(|r| (r.trip, r.start_us / 1000, r.took_us / 1000)).collect();
    assert_eq!(times, [(1, 7, 30), (1, 7, 30), (2, 37, 30)]);
}

#[tokio::test(start_paused = true)]
async fn concurrent_requests_are_capped() {
    let (store, cache) = cache(LEN).await;
    store.inner.put(&Path::from("long"), vec![0u8; (40 * 256 * KIB) as usize].into()).await.unwrap();
    slow(&store, Duration::from_secs(1));
    let scattered: Vec<_> = (0..40).map(|i| i * 256 * KIB..i * 256 * KIB + 10).collect();
    let reader = cache.reader(false);
    reader.read_ranges("long", &scattered).await.unwrap();
    let r = only(&reader);
    assert_eq!((r.requests, r.took_us / 1_000_000), (40, 2), "40 requests, at most 32 at a time");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    /// Whatever is asked for, in whatever order and state of the cache.
    #[test]
    fn reads_match_the_object(
        calls in proptest::collection::vec(proptest::collection::vec((0..LEN, 0..200 * KIB), 1..12), 1..5),
        max in prop_oneof![Just(0u64), Just(100 * KIB), Just(LEN)],
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().start_paused(true).build().unwrap();
        runtime.block_on(async {
            let (_, cache) = cache(max).await;
            let all = content();
            for call in calls {
                let ranges: Vec<_> = call.iter().map(|&(at, len)| at..(at + len).min(LEN)).collect();
                let got = cache.reader(false).read_ranges("seg", &ranges).await.unwrap();
                for (r, bytes) in ranges.iter().zip(got) {
                    assert_eq!(bytes, all.slice(r.start as usize..r.end as usize));
                }
                assert!(cache.bytes_used() <= max);
            }
        });
    }
}
