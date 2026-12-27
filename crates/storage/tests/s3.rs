//! The assumptions the protocol makes about S3, checked against a real server.
//!
//! MinIO's community edition is archived and published as source only, so there is
//! no container image to pull. This was written against the pinned version below,
//! built with Go. MinIO is AGPL: use it as an external server, never commit it.
//! It is a stand-in. Run these tests against the real service before trusting it
//! with data, by setting the variables below to its values. They write a few
//! megabytes under `ns/` with random names, and delete only part of it.
//!
//! ```text
//! export GOBIN="$PWD/target/minio/bin" GOFLAGS=-p=4 CGO_ENABLED=0
//! go install github.com/minio/minio@v0.0.0-20260212201848-7aac2a2c5b7c
//! mkdir -p target/minio/data/coldseek    # a directory here is a bucket
//! export MINIO_ROOT_USER=coldseek MINIO_ROOT_PASSWORD=coldseek-test
//! target/minio/bin/minio server target/minio/data \
//!   --address 127.0.0.1:19400 --console-address 127.0.0.1:19401 &
//!
//! export COLDSEEK_STORE=s3 S3_ENDPOINT=http://127.0.0.1:19400 S3_BUCKET=coldseek S3_ALLOW_HTTP=true
//! export S3_REGION=us-east-1 S3_ACCESS_KEY_ID=coldseek S3_SECRET_ACCESS_KEY=coldseek-test
//! cargo test -p coldseek-storage --test s3 -- --ignored --nocapture
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant};

use coldseek_core::{BlobReader, Error, Manifest, WalOp, keys::Namespace};
use coldseek_storage::{
    BlockCache, FaultPlan, FaultStore, ManifestStore, WalConfig, WalReader, WalWriter, store_from_env,
};
use futures::{StreamExt, future::join_all, stream};
use object_store::{Error as StoreError, ObjectStore, ObjectStoreExt, PutMode, UpdateVersion, path::Path};

/// Every test gets its own namespace, so the test can be repeated on one server.
fn setup(name: &str) -> (Arc<dyn ObjectStore>, Namespace) {
    let store = store_from_env().expect("set the variables shown at the top of this file");
    (store, Namespace::new(&format!("{name}-{:08x}", rand::random::<u32>())).unwrap())
}
fn quick() -> WalConfig {
    WalConfig { linger: Duration::ZERO, ..WalConfig::default() }
}
fn op(id: String) -> WalOp {
    WalOp::Delete(id)
}

#[tokio::test]
#[ignore = "needs a real S3 server, see the top of this file"]
async fn only_one_of_many_conditional_writes_wins() {
    // One round can pass by luck, even on a service that gets this wrong half the time.
    for _ in 0..8 {
        one_round_of_conditional_writes().await;
    }
}

async fn one_round_of_conditional_writes() {
    let (store, ns) = setup("conditional");
    let key = Path::from(ns.manifest());

    let missing = PutMode::Update(UpdateVersion { e_tag: Some("\"0\"".into()), version: None });
    let result = store.put_opts(&key, "x".into(), missing.into()).await;
    assert!(matches!(result, Err(StoreError::Precondition { .. })), "{result:?}");

    let creates = join_all((0..16).map(|i| store.put_opts(&key, format!("{i}").into(), PutMode::Create.into()))).await;
    assert_eq!(creates.iter().filter(|r| r.is_ok()).count(), 1);
    let refused = |r: &object_store::Result<_>| matches!(r, Err(StoreError::AlreadyExists { .. }));
    assert_eq!(creates.iter().filter(|r| refused(r)).count(), 15, "{creates:?}");

    let tag = store.head(&key).await.unwrap().e_tag;
    let update = |i: u32| {
        let mode = PutMode::Update(UpdateVersion { e_tag: tag.clone(), version: None });
        store.put_opts(&key, format!("update {i}").into(), mode.into())
    };
    let updates = join_all((0..16).map(update)).await;
    let winners: Vec<_> = updates.iter().flatten().collect();
    assert_eq!(winners.len(), 1, "{updates:?}");
    assert_eq!(winners[0].e_tag, store.head(&key).await.unwrap().e_tag, "the returned ETag must be usable");
    let refused = |r: &object_store::Result<_>| {
        matches!(r, Err(StoreError::Precondition { .. } | StoreError::AlreadyExists { .. }))
    };
    assert_eq!(updates.iter().filter(|r| refused(r)).count(), 15, "{updates:?}");
}

/// Several writers, one of which loses replies, on one log.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real S3 server, see the top of this file"]
async fn racing_writers_leave_no_gap_and_no_duplicate() {
    const WRITERS: usize = 6;
    const EACH: usize = 15;
    let (store, ns) = setup("race");
    ManifestStore::new(store.clone(), ns.clone()).create(&Manifest::empty(1)).await.unwrap();
    let plan = FaultPlan { seed: 5, fail_after: 0.3, fail_before: 0.1, ..FaultPlan::default() };
    let flaky: Arc<dyn ObjectStore> = Arc::new(FaultStore::new(store.clone(), plan));

    let race = (0..WRITERS).map(|w| {
        let (store, ns) = (if w == 0 { flaky.clone() } else { store.clone() }, ns.clone());
        tokio::spawn(async move {
            let writer = WalWriter::open(store, ns, quick()).await.unwrap();
            let mut acks = vec![];
            for i in 0..EACH {
                let id = format!("{w}.{i}");
                acks.push((writer.append(vec![op(id.clone())]).await.unwrap(), id));
            }
            acks
        })
    });
    let mut acks: Vec<_> = join_all(race).await.into_iter().flat_map(Result::unwrap).collect();
    acks.sort();

    let entries = WalReader::new(store, ns).tail(0).await.unwrap();
    let stored = entries.iter().map(|e| match &e.ops[..] {
        [WalOp::Delete(id)] => (e.seq, id.clone()),
        other => panic!("{other:?}"),
    });
    assert_eq!(stored.collect::<Vec<_>>(), acks);
    assert_eq!(entries.last().unwrap().seq, (WRITERS * EACH) as u64);
}

#[tokio::test]
#[ignore = "needs a real S3 server, see the top of this file"]
async fn a_stale_writer_and_a_stale_reader_notice_the_floor() {
    let (store, ns) = setup("stale");
    let manifests = ManifestStore::new(store.clone(), ns.clone());
    let first = Manifest::empty(1);
    let version = manifests.create(&first).await.unwrap();
    let busy = WalWriter::open(store.clone(), ns.clone(), quick()).await.unwrap();
    let stale = WalWriter::open(store.clone(), ns.clone(), quick()).await.unwrap();
    for i in 0..4 {
        busy.append(vec![op(i.to_string())]).await.unwrap();
    }
    manifests.swap(&Manifest { epoch: 2, wal_indexed: 4, wal_floor: 5, ..first }, &version).await.unwrap();
    for seq in 1..=4 {
        store.delete(&Path::from(ns.wal(seq))).await.unwrap();
    }

    assert_eq!(stale.append(vec![op("stale".into())]).await.unwrap(), 5);
    let reader = WalReader::new(store, ns);
    assert!(matches!(reader.tail(0).await, Err(Error::Conflict(_))));
    assert_eq!(reader.tail(4).await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "needs a real S3 server, see the top of this file"]
async fn ranges_are_exact_or_an_error() {
    let (store, ns) = setup("ranges");
    let key = ns.segment_file("s", "f");
    store.put(&Path::from(key.as_str()), "0123456789".into()).await.unwrap();
    let reader = BlockCache::new(store, 1 << 20).reader(false);

    assert_eq!(reader.read_ranges(&key, &[7..10, 0..2]).await.unwrap(), ["789", "01"]);
    assert_eq!((reader.reads()[0].requests, reader.reads()[0].bytes), (1, 10));
    assert!(matches!(reader.read_range(&key, 5..15).await, Err(Error::Corrupt(_))));
    assert!(reader.read_range(&key, 15..20).await.is_err());
    assert!(matches!(reader.read_range("nope", 0..1).await, Err(Error::NotFound(_))));
}

/// Some services answer reads from a cache that lags behind. The log and the
/// manifest would then hide acknowledged writes, so such a service can't be used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real S3 server, see the top of this file"]
async fn a_read_never_returns_an_older_version() {
    const ROUNDS: usize = 40;
    let (writer, ns) = setup("newest");
    // A second client has its own connections, as another server would.
    let reader = store_from_env().unwrap();
    let key = Path::from(ns.manifest());
    let mut version: UpdateVersion =
        writer.put_opts(&key, "version 0".into(), PutMode::Create.into()).await.unwrap().into();
    let mut problems = Vec::new();
    for round in 1..=ROUNDS {
        let body = format!("version {round}");
        let mode = PutMode::Update(version.clone());
        version = writer.put_opts(&key, body.clone().into(), mode.into()).await.unwrap().into();
        for found in join_all([&reader, &writer, &reader, &writer].map(|store| store.get(&key))).await {
            let found = found.unwrap();
            let tag = found.meta.e_tag.clone();
            let bytes = found.bytes().await.unwrap();
            if bytes != body {
                problems.push(format!("round {round}: read {bytes:?}"));
            }
            if tag != version.e_tag {
                problems.push(format!("round {round}: GET says ETag {tag:?}, PUT said {:?}", version.e_tag));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "{} of {} reads: {:#?}",
        problems.len(),
        ROUNDS * 4,
        &problems[..problems.len().min(6)]
    );
}

/// Readers ask for the next log position before it exists. If "not found" were
/// cached, the entry would stay invisible after it was acknowledged.
#[tokio::test]
#[ignore = "needs a real S3 server, see the top of this file"]
async fn a_key_is_found_as_soon_as_it_exists_and_gone_once_deleted() {
    const ROUNDS: u64 = 15;
    let (writer, ns) = setup("appears");
    let reader = store_from_env().unwrap();
    let missing = |r: object_store::Result<_>| matches!(r, Err(StoreError::NotFound { .. }));
    for seq in 1..=ROUNDS {
        let key = Path::from(ns.wal(seq));
        assert!(missing(reader.get(&key).await), "round {seq}: a key nobody wrote");
        writer.put_opts(&key, "entry".into(), PutMode::Create.into()).await.unwrap();
        let found = reader.get(&key).await.unwrap_or_else(|e| panic!("round {seq}: just written, but {e}"));
        assert_eq!(found.bytes().await.unwrap(), "entry");

        writer.delete(&key).await.unwrap();
        assert!(missing(reader.get(&key).await), "round {seq}: a deleted key");
        writer.put_opts(&key, "again".into(), PutMode::Create.into()).await.unwrap();
        assert_eq!(reader.get(&key).await.unwrap().bytes().await.unwrap(), "again", "round {seq}");
    }
}

/// Segments are uploaded in parts and then read in small pieces.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a real S3 server, see the top of this file"]
async fn an_upload_in_parts_can_be_read_in_pieces() {
    const PART: usize = 16 << 20;
    const LEN: usize = PART + (2 << 20);
    let (store, ns) = setup("parts");
    let key = Path::from(ns.segment_file("s", "large"));
    // Every 4 bytes hold their own position, so a wrong offset is noticed.
    let data: Vec<u8> = (0..LEN as u32 / 4).flat_map(u32::to_le_bytes).collect();
    let started = Instant::now();
    let mut upload = store.put_multipart(&key).await.unwrap();
    for part in data.chunks(PART) {
        upload.put_part(part.to_vec().into()).await.unwrap();
    }
    upload.complete().await.unwrap();
    println!("uploaded {} MB in {:.1?}", LEN >> 20, started.elapsed());

    let piece = |i: usize| (i * 547_001 % (LEN - 65_536)) as u64;
    let mut starts: Vec<u64> = (0..64).map(piece).collect();
    starts.push(PART as u64 - 100);
    for (name, starts) in [("one at a time", &starts[..12]), ("32 at once", &starts[..])] {
        let read = |start: u64| {
            let (store, key) = (&store, &key);
            async move {
                let since = Instant::now();
                let bytes = store.get_range(key, start..start + 65_536).await.unwrap();
                (start, bytes, since.elapsed())
            }
        };
        let width = if name == "32 at once" { 32 } else { 1 };
        let results: Vec<_> = stream::iter(starts.iter().copied()).map(read).buffer_unordered(width).collect().await;
        for (start, bytes, _) in &results {
            assert_eq!(bytes[..], data[*start as usize..*start as usize + 65_536], "at {start}");
        }
        let mut times: Vec<_> = results.iter().map(|r| r.2).collect();
        times.sort_unstable();
        println!("64 KB reads, {name}: median {:.0?}, slowest {:.0?}", times[times.len() / 2], times[times.len() - 1]);
    }
}
