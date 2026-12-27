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

/// Seed of a vector opposite to the query's.
const FAR: u64 = 2;

fn titled(id: &str, seed: u64, title: &str, body: &str, year: i64) -> Document {
    let attrs = Attrs::from([("year".into(), AttrValue::Int(year))]);
    Document { id: id.into(), vector: vector(seed), title: title.into(), text: body.into(), attrs }
}

/// The paper called "Deep Learning" says it nowhere else, and its vector points
/// away from the query's. The others are about deep learning by every other measure.
fn papers_on_deep_learning() -> Vec<Document> {
    let follower = |i: u64| {
        let body = "deep learning ".repeat(3 + i as usize % 7);
        titled(&format!("follower-{i}"), 100 + i, "Deep learning for learning", &body, 2020)
    };
    let filler = "a survey of representations with many layers ".repeat(8);
    let mut docs: Vec<Document> = (0..150).map(follower).collect();
    docs.push(titled("the-one", FAR, "Deep Learning", &filler, 2015));
    docs
}

fn deep_learning(mode: Mode) -> SearchRequest {
    SearchRequest {
        mode,
        vector: Some(vector(FAR).iter().map(|x| -x).collect()),
        probes: Some(1000),
        ..text("deep learning")
    }
}

#[tokio::test]
async fn an_exact_title_comes_first_before_and_after_indexing() {
    let (_, e) = setup();
    e.upsert(&ns(), papers_on_deep_learning()).await.unwrap();
    for stage in ["tail", "segment"] {
        for mode in [Mode::Text, Mode::Hybrid] {
            let hits = e.search(&ns(), deep_learning(mode)).await.unwrap().hits;
            assert_eq!(hits[0].id, "the-one", "{stage} {mode:?}");
            assert_eq!(hits[0].text_rank, Some(1));
            assert_eq!(hits.len(), 10);
            assert!(hits.is_sorted_by(|a, b| a.score >= b.score), "{stage} {mode:?}");
        }
        let hits = e.search(&ns(), deep_learning(Mode::Vector)).await.unwrap().hits;
        assert!(hits.iter().all(|h| h.id != "the-one"), "vector search knows nothing of titles");
        e.compact(&ns()).await.unwrap();
    }
}

/// The same words in another order get the same scores, but are no title.
#[tokio::test]
async fn an_exact_title_leaves_the_other_results_alone() {
    let (_, e) = setup();
    e.upsert(&ns(), papers_on_deep_learning()).await.unwrap();
    for _ in ["tail", "segment"] {
        for mode in [Mode::Text, Mode::Hybrid] {
            let found = |query: &str, k| {
                let req = SearchRequest { text: query.into(), k, ..deep_learning(mode) };
                let e = &e;
                async move {
                    let hits = e.search(&ns(), req).await.unwrap().hits;
                    hits.into_iter().map(|h| (h.id, h.score)).collect::<Vec<_>>()
                }
            };
            let (title, words) = (found("deep learning", 10).await, found("learning deep", 9).await);
            assert!(words.iter().all(|(id, _)| id != "the-one"));
            assert_eq!(title[0].0, "the-one");
            assert_eq!(title[1..], words, "{mode:?}");
        }
        e.compact(&ns()).await.unwrap();
    }
}

#[tokio::test]
async fn documents_that_share_a_title_come_first_wherever_they_are() {
    let (_, e) = setup();
    e.upsert(&ns(), papers_on_deep_learning()).await.unwrap();
    e.compact(&ns()).await.unwrap();
    e.upsert(&ns(), vec![titled("the-other", 3, "Deep learning.", "unrelated", 2021)]).await.unwrap();
    for mode in [Mode::Text, Mode::Hybrid] {
        let mut first = ids(&e, deep_learning(mode)).await;
        first.truncate(2);
        first.sort();
        assert_eq!(first, ["the-one", "the-other"], "{mode:?}");
    }
}

#[tokio::test]
async fn a_whole_title_beats_a_title_with_words_added_in_another_segment() {
    let (_, e) = setup();
    let part = "attention is all you need ".repeat(9);
    e.upsert(&ns(), vec![titled("part", 1, "Attention Is All You Need", &part, 2017)]).await.unwrap();
    e.compact(&ns()).await.unwrap();
    let req = SearchRequest { text: "attention is all you need transformer".into(), ..deep_learning(Mode::Text) };
    assert_eq!(ids(&e, req.clone()).await, ["part"]);
    let whole = titled("whole", 2, "Attention is all you need, transformers", "unrelated words", 2024);
    e.upsert(&ns(), vec![whole]).await.unwrap();
    assert_eq!(ids(&e, req).await, ["whole", "part"]);
}

#[tokio::test]
async fn an_exact_title_still_obeys_filters_updates_and_deletes() {
    let (_, e) = setup();
    e.upsert(&ns(), papers_on_deep_learning()).await.unwrap();
    e.compact(&ns()).await.unwrap();
    let finds = |year: i64| {
        let filter = Some(Filter::Range { attr: "year".into(), gte: Some(year), lte: None });
        let e = &e;
        async move {
            let req = SearchRequest { filter, ..deep_learning(Mode::Hybrid) };
            ids(e, req).await.contains(&"the-one".to_owned())
        }
    };
    assert!(finds(2015).await);
    assert!(!finds(2016).await, "filtered out");
    e.upsert(&ns(), vec![titled("the-one", FAR, "Another title", "unrelated", 2015)]).await.unwrap();
    assert!(!finds(2015).await, "renamed");
    e.upsert(&ns(), papers_on_deep_learning()).await.unwrap();
    assert!(finds(2015).await, "back again");
    e.delete(&ns(), vec!["the-one".into()]).await.unwrap();
    assert!(!finds(2015).await, "deleted");
}
