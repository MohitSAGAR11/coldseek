use std::sync::Arc;
use std::time::Duration;

use coldseek_storage::{FaultPlan, FaultStore};
use futures::TryStreamExt;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, memory::InMemory, path::Path};
use tokio::time::{Instant, timeout};

fn wrap(plan: FaultPlan) -> (Arc<InMemory>, FaultStore) {
    let inner = Arc::new(InMemory::new());
    (inner.clone(), FaultStore::new(inner, plan))
}
fn key(i: usize) -> Path {
    Path::from(format!("k/{i}"))
}

/// Runs a fixed workload and returns what the caller saw, with timings.
async fn outcomes(seed: u64) -> Vec<(bool, bool, u128)> {
    let plan = FaultPlan {
        seed,
        fail_before: 0.2,
        fail_after: 0.2,
        throttle: 0.1,
        max_latency_ms: 40,
        ..FaultPlan::default()
    };
    let (inner, store) = wrap(plan);
    let started = Instant::now();
    let mut seen = vec![];
    for i in 0..60 {
        let acked = store.put(&key(i), "x".into()).await.is_ok();
        seen.push((acked, inner.head(&key(i)).await.is_ok(), started.elapsed().as_micros()));
    }
    seen
}

#[tokio::test(start_paused = true)]
async fn a_seed_replays_exactly() {
    let first = outcomes(7).await;
    assert_eq!(first, outcomes(7).await);
    assert_ne!(first, outcomes(8).await);
    assert!(first.iter().any(|&(acked, stored, _)| !acked && stored), "no lost reply in the sample");
    assert!(first.iter().any(|&(acked, stored, _)| !acked && !stored), "no failed request in the sample");
    assert!(first.iter().all(|&(acked, stored, _)| stored || !acked), "acknowledged but not stored");
}

#[tokio::test(start_paused = true)]
async fn each_fault_has_its_documented_effect() {
    let (inner, store) = wrap(FaultPlan { fail_after: 1.0, ..Default::default() });
    assert!(store.put(&key(0), "x".into()).await.is_err());
    assert!(inner.head(&key(0)).await.is_ok());
    assert!(store.get(&key(0)).await.is_ok(), "only writes can lose a reply that matters");
    assert!(store.delete(&key(0)).await.is_err());
    assert!(inner.head(&key(0)).await.is_err());

    let (inner, store) = wrap(FaultPlan { fail_before: 1.0, ..Default::default() });
    assert!(store.put(&key(0), "x".into()).await.is_err());
    assert!(store.get(&key(0)).await.is_err());
    assert!(inner.head(&key(0)).await.is_err());

    let (inner, store) = wrap(FaultPlan { throttle: 1.0, ..Default::default() });
    let error = store.put(&key(0), "x".into()).await.unwrap_err().to_string();
    assert!(error.contains("429"), "{error}");
    assert!(inner.head(&key(0)).await.is_err());
}

/// A client-side timeout does not recall a request already on the wire.
#[tokio::test(start_paused = true)]
async fn a_write_can_land_after_the_caller_gave_up() {
    let (inner, store) = wrap(FaultPlan { seed: 1, max_latency_ms: 60_000, ..Default::default() });
    assert!(timeout(Duration::from_millis(1), store.put(&key(0), "x".into())).await.is_err());
    assert!(inner.head(&key(0)).await.is_err());
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert!(inner.head(&key(0)).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn a_killed_store_fails_every_call() {
    let (inner, store) = wrap(FaultPlan::default());
    store.put(&key(0), "x".into()).await.unwrap();
    store.kill();

    assert!(store.put(&key(1), "x".into()).await.is_err());
    assert!(store.get(&key(0)).await.is_err());
    assert!(store.head(&key(0)).await.is_err());
    assert!(store.delete(&key(0)).await.is_err());
    assert!(store.list(None).try_collect::<Vec<_>>().await.is_err());
    assert!(store.list_with_delimiter(None).await.is_err());
    assert!(store.copy(&key(0), &key(2)).await.is_err());
    assert!(store.put_multipart(&key(3)).await.is_err());
    assert_eq!(inner.list(None).try_collect::<Vec<_>>().await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn without_faults_it_is_transparent() {
    let (_, store) = wrap(FaultPlan::default());
    store.put_opts(&key(0), "abc".into(), PutMode::Create.into()).await.unwrap();
    assert!(store.put_opts(&key(0), "abc".into(), PutMode::Create.into()).await.is_err());
    store.copy(&key(0), &key(1)).await.unwrap();
    assert_eq!(store.get_range(&key(1), 1..3).await.unwrap(), "bc");
    let mut upload = store.put_multipart(&key(2)).await.unwrap();
    upload.put_part("part".into()).await.unwrap();
    upload.complete().await.unwrap();
    store.delete(&key(0)).await.unwrap();
    assert_eq!(store.list(None).try_collect::<Vec<_>>().await.unwrap().len(), 2);
}
