//! Slow storage, callers that give up, wrong settings, and what is left behind.

mod common;

use std::{
    sync::{Arc, atomic::Ordering::SeqCst},
    time::{Duration, Instant},
};

use coldseek_core::{
    Document, Error, Manifest,
    service::{Mode, SearchRequest, SearchService},
};
use coldseek_engine::{Engine, EngineConfig};
use coldseek_storage::{ManifestStore, WalConfig};
use common::{Recorder, docs, ns};
use tokio::time::{sleep, timeout};

fn cfg() -> EngineConfig {
    EngineConfig {
        dim: 2,
        compact_after: None,
        wal: WalConfig { linger: Duration::from_millis(1), ..WalConfig::default() },
        ..EngineConfig::default()
    }
}

fn server(store: &Arc<Recorder>, cfg: EngineConfig) -> Engine {
    Engine::new(store.clone(), cfg)
}

async fn manifest(store: &Arc<Recorder>) -> Manifest {
    ManifestStore::new(store.clone(), ns()).load().await.unwrap().unwrap().0
}

fn text(q: &str) -> SearchRequest {
    SearchRequest { mode: Mode::Text, text: q.into(), vector: None, k: 5, filter: None, probes: None, fresh: false }
}

/// Its writes would be acknowledged, and then break every search and compaction.
#[tokio::test]
async fn a_server_set_to_another_dimension_cannot_write() {
    let store = Arc::new(Recorder::default());
    server(&store, cfg()).upsert(&ns(), docs(0..3)).await.unwrap();
    let wrong = server(&store, EngineConfig { dim: 3, ..cfg() });
    let doc = Document { vector: vec![1.0, 0.0, 0.0], ..docs(9..10).remove(0) };

    assert!(matches!(wrong.upsert(&ns(), vec![doc]).await, Err(Error::InvalidInput(_))));
    assert!(matches!(wrong.delete(&ns(), vec!["doc-1".into()]).await, Err(Error::InvalidInput(_))));
    assert_eq!(server(&store, cfg()).stats(&ns()).await.unwrap().documents, 3);
}

/// A request takes a second. Opening needs four in a row, and nobody waits for more
/// than three. A check of an open namespace needs two.
#[tokio::test(start_paused = true)]
async fn a_slow_open_finishes_even_if_every_caller_gives_up() {
    let store = Arc::new(Recorder::default());
    server(&store, cfg()).bulk_load(&ns(), docs(0..50)).await.unwrap();
    store.delay_ms.store(1_000, SeqCst);
    let e = server(&store, cfg());

    let mut answered = 0;
    for _ in 0..20 {
        answered += u32::from(timeout(Duration::from_secs(3), e.stats(&ns())).await.is_ok());
        sleep(Duration::from_millis(100)).await;
    }

    assert!(answered > 0, "no caller ever got an answer");
    assert_eq!(store.take().iter().filter(|k| k.ends_with("/vectors")).count(), 1, "loaded more than once");
}

#[tokio::test]
async fn falling_behind_the_log_does_not_reload_open_segments() {
    let store = Arc::new(Recorder::default());
    let cfg = EngineConfig { wal_keep: 2, ..cfg() };
    let (a, b) = (server(&store, cfg.clone()), server(&store, cfg));
    a.bulk_load(&ns(), docs(0..50)).await.unwrap();
    a.stats(&ns()).await.unwrap();
    for i in 50..60 {
        b.upsert(&ns(), docs(i..i + 1)).await.unwrap();
    }
    b.compact(&ns()).await.unwrap();
    let first = manifest(&store).await.segments[0].vectors.key.clone();
    store.take();

    assert_eq!(a.stats(&ns()).await.unwrap().documents, 60);
    assert!(!store.take().contains(&first), "the open segment was read again");
}

#[tokio::test]
async fn a_missing_file_is_reported_as_damage_and_not_retried_in_vain() {
    let store = Arc::new(Recorder::default());
    server(&store, cfg()).bulk_load(&ns(), docs(0..50)).await.unwrap();
    store.remove(&manifest(&store).await.segments[0].docs.key).await;
    store.take();

    let result = server(&store, cfg()).stats(&ns()).await;

    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    let reads = store.take().iter().filter(|k| k.ends_with("/vectors")).count();
    assert_eq!(reads, 1, "every request would load the whole index again and again");
}

/// `latest` would hide this, so nothing reads until the end.
#[tokio::test]
async fn writes_alone_compact_no_more_often_than_configured() {
    let store = Arc::new(Recorder::default());
    let e = server(&store, EngineConfig { compact_after: Some(8), merge_fanin: 1000, ..cfg() });
    for i in 0..80 {
        e.upsert(&ns(), docs(i..i + 1)).await.unwrap();
        sleep(Duration::from_millis(15)).await;
    }
    sleep(Duration::from_millis(300)).await;
    let segments = manifest(&store).await.segments.len();
    assert!((5..=11).contains(&segments), "{segments} segments from 80 writes, compacting after 8");
}

#[tokio::test]
async fn many_documents_in_few_batches_are_compacted_too() {
    let store = Arc::new(Recorder::default());
    let e = server(&store, EngineConfig { compact_after: Some(1000), compact_after_docs: 200, ..cfg() });
    e.upsert(&ns(), docs(0..150)).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    assert_eq!(manifest(&store).await.segments.len(), 0);
    e.upsert(&ns(), docs(150..300)).await.unwrap();
    sleep(Duration::from_millis(400)).await;
    assert_eq!(manifest(&store).await.segments.len(), 1);
}

/// All of it is in memory at once, on a server that has 512 MB.
#[tokio::test]
async fn a_merge_never_takes_more_rows_than_allowed() {
    let store = Arc::new(Recorder::default());
    let e = server(&store, EngineConfig { merge_max_rows: 100, merge_fanin: 3, ..cfg() });
    let mut largest = 0;
    for i in 0..20 {
        e.upsert(&ns(), docs(i * 30..(i + 1) * 30)).await.unwrap();
        largest = largest.max(e.compact(&ns()).await.unwrap().documents_written);
    }
    assert!(largest <= 100, "one compaction held {largest} documents");
    assert_eq!(e.stats(&ns()).await.unwrap().documents, 600);
    let segments = manifest(&store).await.segments.len();
    assert!(segments <= 12, "{segments} segments: merging has stopped");
}

/// Leftovers lose nothing, but they are paid for forever.
#[tokio::test]
async fn compaction_leaves_no_files_behind() {
    let store = Arc::new(Recorder::default());
    let cfg = EngineConfig { merge_fanin: 3, retire_grace: Duration::ZERO, wal_keep: 2, ..cfg() };
    let (a, b) = (server(&store, cfg.clone()), server(&store, cfg));
    let (mut conflicts, mut retired) = (0, std::collections::BTreeSet::new());
    for i in 0..12 {
        a.upsert(&ns(), docs(i * 5..i * 5 + 7)).await.unwrap();
        let ns = ns();
        for outcome in <[_; 2]>::from(tokio::join!(a.compact(&ns), b.compact(&ns))) {
            match outcome {
                Ok(_) => {}
                Err(Error::Conflict(_)) => conflicts += 1,
                Err(e) => panic!("{e}"),
            }
        }
        retired.extend(manifest(&store).await.retired.into_iter().map(|r| r.key));
    }
    assert!(conflicts > 0, "the servers never raced, so this proved nothing");

    // Files retired by one compaction are deleted by the next.
    assert!(!retired.is_empty(), "nothing was retired, so this proves nothing");
    a.upsert(&ns(), docs(0..1)).await.unwrap();
    a.compact(&ns()).await.unwrap();
    let objects = store.keys().await;
    assert!(retired.iter().all(|key| !objects.contains_key(key)), "retired files are still stored");

    let now = manifest(&store).await;
    let retired = now.retired.iter().map(|r| r.key.clone());
    let named = now.segments.iter().flat_map(|s| {
        let files = [Some(&s.vectors), Some(&s.text), Some(&s.filters), Some(&s.docs), s.raw.as_ref()];
        files.into_iter().chain([s.tombstones.as_ref()]).flatten().map(|f| f.key.clone()).collect::<Vec<_>>()
    });
    let used: std::collections::BTreeSet<String> = named.chain(retired).collect();
    let objects = store.keys().await;
    let unused: Vec<_> = objects.keys().filter(|k| k.contains("/segments/") && !used.contains(*k)).collect();
    assert!(unused.is_empty(), "{unused:#?}");
    let log: Vec<_> = objects.keys().filter(|k| k.contains("/wal/")).collect();
    assert!(log.iter().all(|k| **k >= ns().wal(now.wal_floor)), "floor {}: {log:?}", now.wal_floor);
}

#[tokio::test(start_paused = true)]
async fn a_failed_upload_removes_the_files_that_were_stored() {
    let store = Arc::new(Recorder::default());
    let e = server(&store, cfg());
    e.upsert(&ns(), docs(0..20)).await.unwrap();
    *store.refuse.lock().unwrap() = Some("/docs");
    assert!(matches!(e.compact(&ns()).await, Err(Error::Storage(_))));
    let left: Vec<_> = store.keys().await.into_keys().filter(|k| k.contains("/segments/")).collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Both find the namespace absent, and only one can create it.
#[tokio::test]
async fn a_bulk_load_that_loses_the_race_removes_its_files() {
    let store = Arc::new(Recorder::default());
    let (a, b, ns) = (server(&store, cfg()), server(&store, cfg()), ns());
    let results = <[_; 2]>::from(tokio::join!(a.bulk_load(&ns, docs(0..50)), b.bulk_load(&ns, docs(0..50))));
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
    let winner = manifest(&store).await.segments[0].id.clone();
    let left: Vec<_> =
        store.keys().await.into_keys().filter(|k| k.contains("/segments/") && !k.contains(&winner)).collect();
    assert!(left.is_empty(), "{left:?}");
}

/// One thread for everything, as on a tenth of a core. Health checks share it.
#[tokio::test]
async fn searching_a_long_tail_does_not_freeze_the_server() {
    let store = Arc::new(Recorder::default());
    let e = server(&store, cfg());
    let long = |d: Document| Document { text: format!("{} filler words", d.title).repeat(60), ..d };
    e.upsert(&ns(), docs(0..4000).into_iter().map(long).collect()).await.unwrap();
    e.stats(&ns()).await.unwrap();

    let started = Instant::now();
    let search = async { e.search(&ns(), text("word42")).await.unwrap().hits.len() };
    let longest_gap = async {
        let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
        loop {
            sleep(Duration::from_millis(1)).await;
            longest = longest.max(last.elapsed());
            last = Instant::now();
            if longest > Duration::from_secs(60) {
                return longest;
            }
            LONGEST.store(longest.as_micros() as u64, SeqCst);
        }
    };
    tokio::select! {
        biased;
        _ = longest_gap => unreachable!(),
        hits = search => assert_eq!(hits, 1),
    }
    let (took, gap) = (started.elapsed(), Duration::from_micros(LONGEST.load(SeqCst)));
    assert!(gap < took / 2, "nothing else ran for {gap:?} of a search that took {took:?}");
    assert!(gap > Duration::ZERO, "the other task never ran at all in {took:?}");
}

static LONGEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
