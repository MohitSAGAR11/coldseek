//! The trace is what the demo shows and what the bill is estimated from, so it
//! must agree with an independent count of what reached the store.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering::SeqCst},
    },
    time::Duration,
};

use async_trait::async_trait;
use coldseek_core::{
    Attrs, Document, Error,
    keys::Namespace,
    service::{Mode, QueryTrace, SearchRequest, SearchService},
};
use coldseek_engine::{Engine, EngineConfig};
use futures::stream::BoxStream;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore, PutMultipartOptions,
    PutOptions, PutPayload, PutResult, Result, memory::InMemory, path::Path,
};

/// Counts reads. Each takes a moment, so that concurrent callers overlap.
#[derive(Debug, Default)]
struct Counting {
    inner: InMemory,
    reads: AtomicU32,
}

impl Counting {
    /// Reads since the last call.
    fn take(&self) -> u32 {
        self.reads.swap(0, SeqCst)
    }
}

impl fmt::Display for Counting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Counting")
    }
}

#[async_trait]
impl ObjectStore for Counting {
    async fn put_opts(&self, at: &Path, payload: PutPayload, opts: PutOptions) -> Result<PutResult> {
        self.inner.put_opts(at, payload, opts).await
    }
    async fn put_multipart_opts(&self, at: &Path, opts: PutMultipartOptions) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(at, opts).await
    }
    async fn get_opts(&self, at: &Path, options: GetOptions) -> Result<GetResult> {
        self.reads.fetch_add(1, SeqCst);
        tokio::time::sleep(Duration::from_millis(2)).await;
        self.inner.get_opts(at, options).await
    }
    fn delete_stream(&self, keys: BoxStream<'static, Result<Path>>) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(keys)
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

fn server(store: &Arc<Counting>) -> Engine {
    Engine::new(store.clone(), EngineConfig { dim: 2, compact_after: None, ..EngineConfig::default() })
}

fn ns() -> Namespace {
    Namespace::new("test").unwrap()
}

fn docs(range: std::ops::Range<u32>) -> Vec<Document> {
    let doc = |i: u32| Document {
        id: format!("doc-{i}"),
        vector: vec![(i as f32).cos(), (i as f32).sin()],
        title: format!("word{i}"),
        text: "shared".into(),
        attrs: Attrs::new(),
    };
    range.map(doc).collect()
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

fn requests(trace: &QueryTrace, stage: Option<&str>) -> u32 {
    trace.reads.iter().filter(|r| stage.is_none_or(|s| r.stage == s)).map(|r| r.requests).sum()
}

async fn loaded() -> Arc<Counting> {
    let store = Arc::new(Counting::default());
    server(&store).bulk_load(&ns(), docs(0..500)).await.unwrap();
    store
}

#[tokio::test]
async fn the_trace_counts_every_read_a_search_makes() {
    let store = loaded().await;
    let (e, other) = (server(&store), server(&store));

    store.take();
    let first = search(&e, false).await;
    assert_eq!(requests(&first, None), store.take(), "opening the namespace: {first:#?}");
    assert!(requests(&first, Some("open")) > 0, "{first:#?}");

    let warm = search(&e, false).await;
    assert_eq!(requests(&warm, None), store.take(), "nothing changed: {warm:#?}");
    assert_eq!(requests(&warm, Some("freshness")), 4, "manifest, two log positions, manifest");

    let cold = search(&e, true).await;
    assert_eq!(requests(&cold, None), store.take(), "bypassing the cache: {cold:#?}");

    other.upsert(&ns(), docs(500..503)).await.unwrap();
    store.take();
    let changed = search(&e, false).await;
    assert_eq!(changed.wal_docs_scanned, 3);
    assert_eq!(requests(&changed, None), store.take(), "another server wrote: {changed:#?}");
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
    let store = Arc::new(Counting::default());
    let e = server(&store);
    assert!(matches!(e.search(&ns(), hybrid(false)).await, Err(Error::NotFound(_))));
    e.upsert(&ns(), docs(0..3)).await.unwrap();
    assert_eq!(search(&e, false).await.wal_docs_scanned, 3);
}
