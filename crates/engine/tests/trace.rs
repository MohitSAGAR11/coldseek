//! The trace is what the demo shows and what the bill is estimated from, so it
//! must agree with an independent count of what reached the store.

mod common;

use std::sync::Arc;

use coldseek_core::{
    Error,
    service::{Mode, QueryTrace, SearchRequest, SearchService},
};
use coldseek_engine::{Engine, EngineConfig};
use common::{Recorder, docs, ns};

fn server(store: &Arc<Recorder>) -> Engine {
    Engine::new(store.clone(), EngineConfig { dim: 2, compact_after: None, ..EngineConfig::default() })
}

fn hybrid(fresh: bool) -> SearchRequest {
    SearchRequest {
        mode: Mode::Hybrid,
        text: "word42 shared".into(),
        vector: Some(vec![1.0, 0.0]),
        k: 5,
        filter: None,
        probes: None,
        fresh,
    }
}

async fn search(e: &Engine, fresh: bool) -> QueryTrace {
    e.search(&ns(), hybrid(fresh)).await.unwrap().trace
}

fn count(store: &Recorder) -> u32 {
    store.take().len() as u32
}

fn requests(trace: &QueryTrace, stage: Option<&str>) -> u32 {
    trace.reads.iter().filter(|r| stage.is_none_or(|s| r.stage == s)).map(|r| r.requests).sum()
}

async fn loaded() -> Arc<Recorder> {
    let store = Arc::new(Recorder::default());
    server(&store).bulk_load(&ns(), docs(0..500)).await.unwrap();
    store
}

#[tokio::test]
async fn the_trace_counts_every_read_a_search_makes() {
    let store = loaded().await;
    let (e, other) = (server(&store), server(&store));

    count(&store);
    let first = search(&e, false).await;
    assert_eq!(requests(&first, None), count(&store), "opening the namespace: {first:#?}");
    assert!(requests(&first, Some("open")) > 0, "{first:#?}");

    let warm = search(&e, false).await;
    assert_eq!(requests(&warm, None), count(&store), "nothing changed: {warm:#?}");
    assert_eq!(requests(&warm, Some("freshness")), 4, "manifest, two log positions, manifest");

    let cold = search(&e, true).await;
    assert_eq!(requests(&cold, None), count(&store), "bypassing the cache: {cold:#?}");

    other.upsert(&ns(), docs(500..503)).await.unwrap();
    count(&store);
    let changed = search(&e, false).await;
    assert_eq!(changed.wal_docs_scanned, 3);
    assert_eq!(requests(&changed, None), count(&store), "another server wrote: {changed:#?}");
}

#[tokio::test]
async fn round_trips_are_the_steps_a_query_waited_for_one_after_another() {
    let store = loaded().await;
    let e = server(&store);
    // The manifest, the log, the manifest again, the indexes, then at most three.
    let first = search(&e, false).await.round_trips;
    assert!((5..=7).contains(&first), "{first}");
    // The check runs beside the search, so the longer of the two counts.
    assert_eq!(search(&e, false).await.round_trips, 2);
    let cold = search(&e, true).await.round_trips;
    assert!((2..=3).contains(&cold), "{cold}");
}

#[tokio::test]
async fn first_searches_that_arrive_together_open_the_namespace_once() {
    let store = loaded().await;
    let alone = requests(&search(&server(&store), false).await, Some("open"));

    let e = server(&store);
    let traces = futures::future::join_all((0..6).map(|_| search(&e, false))).await;

    assert_eq!(traces.iter().map(|t| requests(t, Some("open"))).sum::<u32>(), alone);
}

#[tokio::test]
async fn a_namespace_that_does_not_exist_can_still_be_created_later() {
    let store = Arc::new(Recorder::default());
    let e = server(&store);
    assert!(matches!(e.search(&ns(), hybrid(false)).await, Err(Error::NotFound(_))));
    e.upsert(&ns(), docs(0..3)).await.unwrap();
    assert_eq!(search(&e, false).await.wal_docs_scanned, 3);
}
