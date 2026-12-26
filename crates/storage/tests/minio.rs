//! The assumptions the protocol makes about S3, checked against a real server.
//!
//! MinIO's community edition is archived and published as source only, so there is
//! no container image to pull. This was written against the pinned version below,
//! built with Go. MinIO is AGPL: use it as an external server, never commit it.
//! It is a stand-in. The last check before a release is these tests against R2.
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
//! cargo test -p coldseek-storage --test minio -- --ignored
//! ```

use std::sync::Arc;
use std::time::Duration;

use coldseek_core::{BlobReader, Error, Manifest, WalOp, keys::Namespace};
use coldseek_storage::{
    BlockCache, FaultPlan, FaultStore, ManifestStore, WalConfig, WalReader, WalWriter, store_from_env,
};
use futures::future::join_all;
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
