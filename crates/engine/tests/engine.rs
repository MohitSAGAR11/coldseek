//! End-to-end behaviour on an in-memory object store.

use std::{sync::Arc, time::Duration};

use coldseek_core::{
    AttrValue, Attrs, Document, Error, Filter, WalOp,
    keys::Namespace,
    service::{Mode, SearchRequest, SearchService},
    wal::{BatchId, WalEntry},
};
use coldseek_engine::{Engine, EngineConfig};
use coldseek_storage::WalConfig;
use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};
use rand::{Rng, SeedableRng, rngs::StdRng};

const DIM: usize = 32;

fn cfg() -> EngineConfig {
    EngineConfig {
        dim: DIM,
        cache_bytes: 16 << 20,
        compact_after: None,
        wal: WalConfig { linger: Duration::from_millis(1), ..WalConfig::default() },
        merge_fanin: 3,
        ..EngineConfig::default()
    }
}

fn ns() -> Namespace {
    Namespace::new("test").unwrap()
}

fn vector(seed: u64) -> Vec<f32> {
    let mut rng = StdRng::seed_from_u64(seed);
    (0..DIM).map(|_| rng.random_range(-1.0..1.0)).collect()
}

/// `word{i}` appears only in document `i`, so a keyword search finds exactly it.
fn doc(i: u64, version: u32) -> Document {
    Document {
        id: format!("doc-{i}"),
        vector: vector(i * 1000 + u64::from(version)),
        title: format!("word{i} version{version}"),
        text: "shared body text".into(),
        attrs: Attrs::from([
            ("year".into(), AttrValue::Int(2000 + (i % 20) as i64)),
            ("categories".into(), AttrValue::List(vec![if i % 2 == 0 { "cs.DB" } else { "cs.LG" }.into()])),
        ]),
    }
}

fn docs(range: std::ops::Range<u64>, version: u32) -> Vec<Document> {
    range.map(|i| doc(i, version)).collect()
}

fn text(q: &str) -> SearchRequest {
    SearchRequest { mode: Mode::Text, text: q.into(), vector: None, k: 10, filter: None, probes: None, fresh: false }
}

fn near(v: Vec<f32>, k: usize) -> SearchRequest {
    SearchRequest {
        mode: Mode::Vector,
        text: String::new(),
        vector: Some(v),
        k,
        filter: None,
        probes: Some(1000),
        fresh: false,
    }
}

async fn ids(e: &Engine, req: SearchRequest) -> Vec<String> {
    e.search(&ns(), req).await.unwrap().hits.into_iter().map(|h| h.id).collect()
}

fn setup() -> (Arc<dyn ObjectStore>, Engine) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    (store.clone(), Engine::new(store, cfg()))
}

#[tokio::test]
async fn a_write_is_searchable_as_soon_as_it_is_acknowledged() {
    let (_, e) = setup();
    for i in 0..5 {
        e.upsert(&ns(), vec![doc(i, 1)]).await.unwrap();
        assert_eq!(ids(&e, text(&format!("word{i}"))).await, [format!("doc-{i}")]);
        assert_eq!(ids(&e, near(vector(i * 1000 + 1), 1)).await, [format!("doc-{i}")]);
    }
}

#[tokio::test]
async fn a_new_server_sees_everything_the_old_one_acknowledged() {
    let (store, e) = setup();
    e.upsert(&ns(), docs(0..100, 1)).await.unwrap();
    e.compact(&ns()).await.unwrap();
    e.upsert(&ns(), docs(100..120, 1)).await.unwrap();
    drop(e);

    let e = Engine::new(store, cfg());
    assert_eq!(e.stats(&ns()).await.unwrap().documents, 120);
    for i in [0, 57, 99, 100, 119] {
        assert_eq!(ids(&e, text(&format!("word{i}"))).await, [format!("doc-{i}")]);
    }
}

#[tokio::test]
async fn one_server_sees_another_servers_writes_immediately() {
    let (store, a) = setup();
    let b = Engine::new(store, cfg());
    a.upsert(&ns(), vec![doc(0, 1)]).await.unwrap();
    assert_eq!(ids(&b, text("word0")).await, ["doc-0"]);
    a.upsert(&ns(), vec![doc(1, 1)]).await.unwrap();
    assert_eq!(ids(&b, text("word1")).await, ["doc-1"], "b had already cached a view");
    b.upsert(&ns(), vec![doc(2, 1)]).await.unwrap();
    a.compact(&ns()).await.unwrap();
    assert_eq!(ids(&b, text("word2")).await, ["doc-2"]);
    assert_eq!(ids(&a, text("word2")).await, ["doc-2"]);
}

#[tokio::test]
async fn updates_and_deletes_hide_old_copies_at_every_stage() {
    let (_, e) = setup();
    e.upsert(&ns(), docs(0..50, 1)).await.unwrap();
    e.compact(&ns()).await.unwrap();
    e.upsert(&ns(), vec![doc(7, 2)]).await.unwrap();
    e.delete(&ns(), vec!["doc-8".into(), "never-existed".into()]).await.unwrap();

    for stage in ["in the log", "compacted once", "compacted twice"] {
        assert_eq!(e.stats(&ns()).await.unwrap().documents, 49, "{stage}");
        assert!(e.get(&ns(), "doc-7").await.unwrap().unwrap().title.contains("version2"), "{stage}");
        assert!(e.get(&ns(), "doc-8").await.unwrap().is_none(), "{stage}");
        assert_eq!(ids(&e, text("word7")).await, ["doc-7"], "{stage}");
        assert!(ids(&e, text("word8")).await.is_empty(), "{stage}");
        assert_eq!(ids(&e, near(vector(7002), 1)).await, ["doc-7"], "{stage}");
        assert_eq!(ids(&e, near(vector(7001), 50)).await.len(), 49, "{stage}: no duplicates, no ghosts");
        e.compact(&ns()).await.unwrap();
    }
}

#[tokio::test]
async fn merging_segments_keeps_every_live_document() {
    let (_, e) = setup();
    for round in 0..8u64 {
        e.upsert(&ns(), docs(round * 20..round * 20 + 20, 1)).await.unwrap();
        e.delete(&ns(), vec![format!("doc-{}", round * 20)]).await.unwrap();
        e.compact(&ns()).await.unwrap();
    }
    let stats = e.stats(&ns()).await.unwrap();
    assert_eq!((stats.documents, stats.wal_entries), (152, 0));
    assert!(stats.segments <= 3, "merging never ran: {stats:?}");
    for i in 0..160 {
        assert_eq!(e.get(&ns(), &format!("doc-{i}")).await.unwrap().is_some(), i % 20 != 0, "doc-{i}");
    }
}

#[tokio::test]
async fn servers_compacting_at_once_lose_nothing() {
    let (store, a) = setup();
    let b = Engine::new(store, cfg());
    for round in 0..6u64 {
        a.upsert(&ns(), docs(round * 10..round * 10 + 5, 1)).await.unwrap();
        b.upsert(&ns(), docs(round * 10 + 5..round * 10 + 10, 1)).await.unwrap();
        let ns = ns();
        let (ra, rb) = tokio::join!(a.compact(&ns), b.compact(&ns));
        for r in [ra, rb] {
            assert!(matches!(r, Ok(_) | Err(Error::Conflict(_))), "{r:?}");
        }
    }
    for e in [&a, &b] {
        assert_eq!(e.stats(&ns()).await.unwrap().documents, 60);
        for i in 0..60 {
            assert!(e.get(&ns(), &format!("doc-{i}")).await.unwrap().is_some(), "doc-{i} lost");
        }
    }
}

#[tokio::test]
async fn filters_give_the_same_answer_before_and_after_indexing() {
    let (_, e) = setup();
    e.upsert(&ns(), docs(0..200, 1)).await.unwrap();
    let filter = Filter::And(vec![
        Filter::Eq { attr: "categories".into(), value: AttrValue::Str("cs.DB".into()) },
        Filter::Range { attr: "year".into(), gte: Some(2010), lte: None },
    ]);
    let req = SearchRequest { filter: Some(filter.clone()), ..near(vector(3), 100) };
    let mut before = ids(&e, req.clone()).await;
    e.compact(&ns()).await.unwrap();
    let mut after = ids(&e, req).await;
    before.sort();
    after.sort();
    let mut want: Vec<_> = docs(0..200, 1).into_iter().filter(|d| filter.matches(&d.attrs)).map(|d| d.id).collect();
    want.sort();
    assert_eq!((&before, &after), (&want, &want));
}

#[tokio::test]
async fn a_cold_query_takes_at_most_three_round_trips_and_a_repeat_reads_nothing() {
    let (_, e) = setup();
    e.bulk_load(&ns(), docs(0..2000, 1)).await.unwrap();
    let hybrid = |fresh| SearchRequest {
        mode: Mode::Hybrid,
        text: "word42 shared".into(),
        vector: Some(vector(42_001)),
        k: 10,
        filter: None,
        probes: None,
        fresh,
    };
    // Opens the namespace, which takes steps of its own. See tests/trace.rs.
    e.stats(&ns()).await.unwrap();
    let cold = e.search(&ns(), hybrid(true)).await.unwrap();
    assert_eq!(cold.hits[0].id, "doc-42");
    assert_eq!((cold.hits[0].vector_rank, cold.hits[0].text_rank), (Some(1), Some(1)));
    assert!(cold.trace.round_trips <= 3, "{:#?}", cold.trace);
    assert!(cold.trace.bytes_fetched > 0);

    e.search(&ns(), hybrid(false)).await.unwrap();
    let warm = e.search(&ns(), hybrid(false)).await.unwrap();
    assert_eq!(warm.trace.bytes_fetched, 0, "{:#?}", warm.trace);
    assert_eq!(
        warm.hits.iter().map(|h| &h.id).collect::<Vec<_>>(),
        cold.hits.iter().map(|h| &h.id).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn background_compaction_keeps_the_log_short() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = Engine::new(store, EngineConfig { compact_after: Some(5), ..cfg() });
    for i in 0..60 {
        e.upsert(&ns(), vec![doc(i, 1)]).await.unwrap();
        e.stats(&ns()).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stats = e.stats(&ns()).await.unwrap();
    assert_eq!(stats.documents, 60);
    assert!(stats.wal_entries < 30, "{stats:?}");
}

#[tokio::test]
async fn bad_requests_are_rejected_clearly() {
    let (_, e) = setup();
    assert!(matches!(e.search(&ns(), text("x")).await, Err(Error::NotFound(_))));
    let wrong = Document { vector: vec![1.0; DIM + 1], ..doc(0, 1) };
    assert!(matches!(e.upsert(&ns(), vec![wrong]).await, Err(Error::InvalidInput(_))));
    let nan = Document { vector: vec![f32::NAN; DIM], ..doc(0, 1) };
    assert!(matches!(e.upsert(&ns(), vec![nan]).await, Err(Error::InvalidInput(_))));
    e.upsert(&ns(), vec![doc(0, 1)]).await.unwrap();
    assert!(matches!(e.search(&ns(), text("  ")).await, Err(Error::InvalidInput(_))));
    assert!(matches!(e.search(&ns(), near(vec![1.0; 3], 5)).await, Err(Error::InvalidInput(_))));
    assert!(matches!(e.bulk_load(&ns(), docs(0..2, 1)).await, Err(Error::Conflict(_))));
}

/// A writer stores a batch and stalls. Its document is indexed, then deleted by
/// someone else. The writer wakes, thinks its entry was lost, and stores it again.
#[tokio::test]
async fn a_batch_stored_twice_cannot_bring_back_a_deleted_document() {
    let entry = |writer, seq, op| WalEntry { id: BatchId { writer, batch: 0 }, seq, ops: vec![op] };
    let upsert = || WalOp::Upsert(doc(1, 1).validated(DIM).unwrap());
    for compact_before_repeat in [false, true] {
        let (store, e) = setup();
        e.bulk_load(&ns(), docs(100..110, 1)).await.unwrap();
        let put = |entry: WalEntry| {
            let store = store.clone();
            async move { store.put(&Path::from(ns().wal(entry.seq)), entry.encode().unwrap().into()).await.unwrap() }
        };
        put(entry(7, 1, upsert())).await;
        put(entry(8, 2, WalOp::Delete("doc-1".into()))).await;
        if compact_before_repeat {
            e.compact(&ns()).await.unwrap();
        }
        put(entry(7, 3, upsert())).await;

        for stage in ["in the log", "indexed"] {
            assert!(e.get(&ns(), "doc-1").await.unwrap().is_none(), "{compact_before_repeat} {stage}");
            assert_eq!(e.stats(&ns()).await.unwrap().documents, 10, "{compact_before_repeat} {stage}");
            e.compact(&ns()).await.unwrap();
        }
        let fresh = WalEntry { id: BatchId { writer: 7, batch: 1 }, seq: 4, ops: vec![upsert()] };
        put(fresh).await;
        assert!(e.get(&ns(), "doc-1").await.unwrap().is_some(), "a later batch from the same writer still counts");
    }
}
