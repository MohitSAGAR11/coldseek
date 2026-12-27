//! Whole-system runs against an unreliable store: several processes appending,
//! being killed and restarted, while an indexer truncates the log and readers
//! check that nothing acknowledged ever disappears. The clock is simulated and
//! all randomness comes from the seed, so a failing seed replays exactly.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use coldseek_core::{Error, Manifest, Result, manifest::Retired, wal::WalEntry};
use coldseek_storage::{
    FaultPlan, FaultStore, ManifestStore, ManifestVersion, WAL_RETENTION, WalConfig, WalReader, WalWriter,
};
use common::{ids, ns, op};
use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};
use rand::{Rng, SeedableRng, rngs::StdRng};
use tokio::time::{Instant, sleep};

const PROCESSES: u64 = 3;
const CLIENTS: u64 = 2;
const APPENDS: u64 = 12;

#[derive(Clone, Copy, PartialEq)]
enum Cleanup {
    Never,
    /// Deletes an entry as soon as it is indexed, which the contract allows.
    Immediate,
    /// Keeps indexed entries for `WAL_RETENTION` first.
    AfterRetention,
}

struct World {
    seed: u64,
    cleanup: Cleanup,
    inner: Arc<InMemory>,
    /// Contents of each published segment. `Manifest::retired` names them, so
    /// that they become visible in the same swap as `wal_indexed`.
    segments: Mutex<HashMap<String, Vec<String>>>,
    acked: Mutex<Vec<(String, u64)>>,
    done: AtomicBool,
}

impl World {
    fn rng(&self, stream: u64) -> StdRng {
        StdRng::seed_from_u64(self.seed.wrapping_mul(1_000_003).wrapping_add(stream))
    }
    fn faulty(&self, stream: u64) -> Arc<FaultStore> {
        let plan = FaultPlan {
            seed: self.rng(stream).random(),
            fail_before: 0.10,
            fail_after: 0.15,
            throttle: 0.05,
            max_latency_ms: 3_000,
            ..FaultPlan::default()
        };
        Arc::new(FaultStore::new(self.inner.clone(), plan))
    }
    fn contents(&self, m: &Manifest, tail: Vec<String>) -> Vec<String> {
        let segments = self.segments.lock().unwrap();
        m.retired.iter().flat_map(|s| segments[&s.key].clone()).chain(tail).collect()
    }
    async fn pause(&self, rng: &mut StdRng, max_ms: u64) {
        sleep(Duration::from_millis(rng.random_range(0..=max_ms))).await;
    }
}

fn config() -> WalConfig {
    WalConfig { linger: Duration::from_millis(50), put_timeout: Duration::from_secs(2), ..WalConfig::default() }
}

/// What a query sees: the segments of one manifest plus the log after them.
async fn visible(world: &World, store: Arc<dyn ObjectStore>, seed: u64) -> Result<Vec<String>> {
    let manifests = ManifestStore::with_seed(store.clone(), ns(), seed);
    let reader = WalReader::with_seed(store, ns(), seed);
    loop {
        let (m, _) = manifests.load().await?.expect("the namespace exists");
        match reader.tail(m.wal_indexed).await {
            Ok(tail) => {
                let expected = m.wal_indexed + 1..;
                assert!(tail.iter().zip(expected).all(|(e, seq)| e.seq == seq), "the tail has a gap");
                return Ok(world.contents(&m, ids(&tail)));
            }
            Err(Error::Conflict(_)) => {}
            Err(e) => return Err(e),
        }
    }
}

/// One server: killed at a random moment the first time, then restarted.
async fn process(world: Arc<World>, p: u64) {
    let mut rng = world.rng(100 + p);
    for life in 0..2u64 {
        let store = world.faulty(1_000 + p * 10 + life);
        let id = u128::from(world.seed) << 32 | u128::from(p * 10 + life);
        let writer = loop {
            match WalWriter::open_as(store.clone(), ns(), config(), id).await {
                Ok(w) => break w,
                Err(e) => assert!(matches!(e, Error::Storage(_)), "{e}"),
            }
        };
        if life == 0 {
            let (doomed, after) = (store.clone(), Duration::from_millis(rng.random_range(0..600_000)));
            tokio::spawn(async move {
                sleep(after).await;
                doomed.kill();
            });
        }
        let clients = (0..CLIENTS).map(|c| client(world.clone(), writer.clone(), format!("{p}.{life}.{c}")));
        futures::future::join_all(clients).await;
    }
}

async fn client(world: Arc<World>, writer: WalWriter, name: String) {
    let mut rng = world.rng(name.bytes().fold(7, |h, b| h * 131 + u64::from(b)));
    let mut last = 0;
    for n in 0..APPENDS {
        world.pause(&mut rng, 90_000).await;
        let id = format!("{name}.{n}");
        match writer.append(vec![op(&id)]).await {
            Ok(seq) => {
                assert!(seq > last, "a client's writes must keep their order");
                last = seq;
                world.acked.lock().unwrap().push((id, seq));
            }
            Err(e) => assert!(matches!(e, Error::Uncertain(_)), "{e}"),
        }
    }
}

async fn indexer(world: Arc<World>) {
    let mut rng = world.rng(200);
    let store = world.faulty(2_000);
    let manifests = ManifestStore::with_seed(store.clone(), ns(), world.seed);
    let reader = WalReader::with_seed(store.clone(), ns(), world.seed);
    let mut published: Vec<(Instant, u64)> = vec![];
    for segment in 0u64.. {
        world.pause(&mut rng, 60_000).await;
        if world.done.load(SeqCst) {
            return;
        }
        // Any failure is handled by starting over from the current manifest.
        let Ok(Some((m, version))) = manifests.load().await else { continue };
        let Ok(tail) = reader.tail(m.wal_indexed).await else { continue };
        let Ok((m, version)) = publish(&world, &manifests, (m, version), &tail, segment).await else { continue };
        published.push((Instant::now(), m.wal_indexed));
        let floor = match world.cleanup {
            Cleanup::Never => continue,
            Cleanup::Immediate => m.wal_indexed + 1,
            Cleanup::AfterRetention => {
                let old = published.iter().filter(|(at, _)| at.elapsed() > WAL_RETENTION);
                old.map(|&(_, indexed)| indexed + 1).max().unwrap_or(1)
            }
        };
        let raised = Manifest { epoch: m.epoch + 1, wal_floor: floor.max(m.wal_floor), ..m };
        if manifests.swap(&raised, &version).await.is_ok() {
            for seq in 1..raised.wal_floor {
                let _ = store.delete(&Path::from(ns().wal(seq))).await;
            }
        }
    }
}

async fn publish(
    world: &World,
    manifests: &ManifestStore,
    (m, version): (Manifest, ManifestVersion),
    tail: &[WalEntry],
    segment: u64,
) -> Result<(Manifest, ManifestVersion)> {
    let Some(last) = tail.last() else { return Ok((m, version)) };
    let key = format!("segment-{segment}");
    world.segments.lock().unwrap().insert(key.clone(), ids(tail));
    let mut next = Manifest { epoch: m.epoch + 1, wal_indexed: last.seq, ..m };
    next.retired.push(Retired { key, retired_at_ms: 0 });
    let version = manifests.swap(&next, &version).await?;
    Ok((next, version))
}

async fn checker(world: Arc<World>) {
    let mut rng = world.rng(300);
    let store = world.faulty(3_000);
    while !world.done.load(SeqCst) {
        world.pause(&mut rng, 30_000).await;
        let before = world.acked.lock().unwrap().clone();
        if let Ok(seen) = visible(&world, store.clone(), world.seed).await {
            let missing: Vec<_> = before.iter().filter(|(id, _)| !seen.contains(id)).collect();
            assert!(missing.is_empty(), "seed {}: acknowledged but invisible: {missing:?}", world.seed);
        }
    }
}

#[derive(Debug, PartialEq)]
struct Outcome {
    acked: Vec<(String, u64)>,
    log: Vec<String>,
    floor: u64,
}

async fn simulate(seed: u64, cleanup: Cleanup) -> Outcome {
    let inner = Arc::new(InMemory::new());
    ManifestStore::new(inner.clone(), ns()).create(&Manifest::empty(1)).await.unwrap();
    let world = Arc::new(World {
        seed,
        cleanup,
        inner: inner.clone(),
        segments: Mutex::default(),
        acked: Mutex::default(),
        done: AtomicBool::new(false),
    });
    let background = [tokio::spawn(indexer(world.clone())), tokio::spawn(checker(world.clone()))];
    let processes: Vec<_> = (0..PROCESSES).map(|p| tokio::spawn(process(world.clone(), p))).collect();
    for task in processes {
        task.await.unwrap();
    }
    world.done.store(true, SeqCst);
    for task in background {
        task.await.unwrap();
    }
    // Let writes that outlived their caller land before looking at the result.
    sleep(Duration::from_secs(60)).await;

    let log = visible(&world, inner.clone(), 0).await.unwrap();
    let floor = ManifestStore::new(inner, ns()).load().await.unwrap().unwrap().0.wal_floor;
    let acked = world.acked.lock().unwrap().clone();
    Outcome { acked, log, floor }
}

/// Copies of each id in the final log.
fn copies(outcome: &Outcome) -> HashMap<&str, usize> {
    outcome.log.iter().fold(HashMap::new(), |mut n, id| {
        *n.entry(id.as_str()).or_default() += 1;
        n
    })
}

async fn check_seeds(cleanup: Cleanup, seeds: std::ops::Range<u64>, exactly_once: bool) -> (usize, usize) {
    let (mut acked, mut repeated) = (0, 0);
    for seed in seeds {
        let outcome = simulate(seed, cleanup).await;
        let copies = copies(&outcome);
        for (id, seq) in &outcome.acked {
            let n = copies.get(id.as_str()).copied().unwrap_or(0);
            assert!(n >= 1, "seed {seed}: {id}, acknowledged at {seq}, is gone");
        }
        let extra = copies.values().filter(|n| **n > 1).count();
        assert!(!exactly_once || extra == 0, "seed {seed}: {extra} batches were stored twice");
        assert!(cleanup == Cleanup::Never || outcome.floor > 1, "seed {seed}: nothing was cleaned up");
        acked += outcome.acked.len();
        repeated += extra;
    }
    (acked, repeated)
}

#[tokio::test(start_paused = true)]
async fn a_seed_replays_exactly() {
    for cleanup in [Cleanup::Never, Cleanup::Immediate, Cleanup::AfterRetention] {
        assert_eq!(simulate(42, cleanup).await, simulate(42, cleanup).await);
    }
}

#[tokio::test(start_paused = true)]
async fn without_cleanup_every_acknowledged_write_is_stored_exactly_once() {
    let (acked, _) = check_seeds(Cleanup::Never, 0..150, true).await;
    assert!(acked > 5_000, "only {acked} writes were acknowledged, so this proved little");
}

#[tokio::test(start_paused = true)]
async fn with_retention_every_acknowledged_write_is_stored_exactly_once() {
    let (acked, _) = check_seeds(Cleanup::AfterRetention, 0..150, true).await;
    assert!(acked > 5_000, "only {acked} writes were acknowledged, so this proved little");
}

/// Deleting entries at once never loses one, but it can store a batch twice: the
/// writer can't tell "indexed already" from "landed on a deleted position".
#[tokio::test(start_paused = true)]
async fn with_immediate_cleanup_nothing_acknowledged_is_lost() {
    let (acked, repeated) = check_seeds(Cleanup::Immediate, 0..150, false).await;
    println!("{acked} acknowledged, {repeated} stored more than once");
    assert!(acked > 5_000, "only {acked} writes were acknowledged, so this proved little");
}

/// Real threads and a real clock, to catch what a single-threaded run can't.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn racing_writers_on_real_threads_leave_no_gap_and_no_duplicate() {
    const WRITERS: u64 = 8;
    const EACH: u64 = 40;
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    ManifestStore::new(inner.clone(), ns()).create(&Manifest::empty(1)).await.unwrap();

    let race = (0..WRITERS).map(|w| {
        let store = inner.clone();
        tokio::spawn(async move {
            let quick = WalConfig { linger: Duration::ZERO, ..config() };
            let writer = WalWriter::open(store, ns(), quick).await.unwrap();
            let mut acks = vec![];
            for i in 0..EACH {
                acks.push((format!("{w}.{i}"), writer.append(vec![op(format!("{w}.{i}"))]).await.unwrap()));
            }
            acks
        })
    });
    let mut acks: Vec<_> = futures::future::join_all(race).await.into_iter().flat_map(|r| r.unwrap()).collect();
    acks.sort_by_key(|(_, seq)| *seq);

    let entries = WalReader::new(inner, ns()).tail(0).await.unwrap();
    let stored: Vec<_> = entries.iter().map(|e| (ids(std::slice::from_ref(e)).concat(), e.seq)).collect();
    assert_eq!(stored, acks);
    assert_eq!(entries.last().unwrap().seq, WRITERS * EACH);
}
