//! Every way a conditional PUT can end, and what the writer may conclude from it.

mod common;

use std::sync::Arc;
use std::time::Duration;

use coldseek_core::{Error, WalOp};
use coldseek_storage::{WAL_RETENTION, WalConfig, WalWriter};
use common::*;
use object_store::{ObjectStoreExt, path::Path};

/// Runs `act` on the first WAL PUT and lets everything else through.
fn first_put(act: Act) -> impl FnMut(Op, &str, &object_store::memory::InMemory) -> Act + Send + 'static {
    let mut act = Some(act);
    move |op, key, _| if op == Op::Put && key.contains("/wal/") { act.take().unwrap_or(Act::Pass) } else { Act::Pass }
}

async fn scripted(act: Act) -> (Arc<ScriptStore>, WalWriter) {
    let store = ScriptStore::new(first_put(act));
    create_ns(&store).await;
    let w = writer(&store).await;
    (store, w)
}

#[tokio::test(start_paused = true)]
async fn positions_start_at_one_and_have_no_gaps() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;

    for i in 1..=5u64 {
        assert_eq!(w.append(vec![op(i)]).await.unwrap(), i);
    }
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["1", "2", "3", "4", "5"]);
}

#[tokio::test(start_paused = true)]
async fn appends_waiting_together_share_one_object() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;

    let acks = futures::future::join_all((0..20).map(|i| w.append(vec![op(i)]))).await;

    assert!(acks.iter().all(|a| *a.as_ref().unwrap() == 1));
    assert_eq!(store.count(Op::Put, "/wal/"), 1);
    assert_eq!(tail(&store, 0).await.unwrap()[0].ops.len(), 20);
}

#[tokio::test(start_paused = true)]
async fn a_batch_stops_at_the_op_limit() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let limited = WalConfig { max_batch_ops: 3, ..cfg() };
    let w = WalWriter::open(store.clone(), ns(), limited).await.unwrap();

    futures::future::join_all((0..7).map(|i| w.append(vec![op(i)]))).await;

    let sizes: Vec<_> = tail(&store, 0).await.unwrap().iter().map(|e| e.ops.len()).collect();
    assert_eq!(sizes, [3, 3, 1]);
}

#[tokio::test(start_paused = true)]
async fn a_batch_never_exceeds_the_byte_limit() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let limited = WalConfig { max_batch_bytes: 1_000, ..cfg() };
    let w = WalWriter::open(store.clone(), ns(), limited).await.unwrap();

    let acks = futures::future::join_all((0..10).map(|i| w.append(vec![op("x".repeat(300 + i))]))).await;

    assert!(acks.iter().all(Result::is_ok));
    let entries = tail(&store, 0).await.unwrap();
    assert!(entries.iter().all(|e| e.encode().unwrap().len() <= 1_000));
    assert_eq!(entries.iter().map(|e| e.ops.len()).sum::<usize>(), 10);
}

#[tokio::test(start_paused = true)]
async fn unusable_appends_are_rejected_and_leave_the_writer_working() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let limited = WalConfig { max_batch_bytes: 1_000, ..cfg() };
    let w = WalWriter::open(store.clone(), ns(), limited).await.unwrap();

    assert!(matches!(w.append(vec![]).await, Err(Error::InvalidInput(_))));
    assert!(matches!(w.append(vec![op("x".repeat(1_000))]).await, Err(Error::InvalidInput(_))));
    assert_eq!(w.append(vec![op("ok")]).await.unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_missing_namespace_is_not_found() {
    let store = ScriptStore::passing();
    assert!(matches!(WalWriter::open(store.clone(), ns(), cfg()).await, Err(Error::NotFound(_))));
    assert!(matches!(tail(&store, 0).await, Err(Error::NotFound(_))));
}

#[tokio::test(start_paused = true)]
async fn a_lost_reply_is_recognised_as_success() {
    let (store, w) = scripted(Act::FailAfter).await;

    assert_eq!(w.append(vec![op("a")]).await.unwrap(), 1);
    assert_eq!(w.append(vec![op("b")]).await.unwrap(), 2);
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["a", "b"]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_put_is_retried_at_the_same_position() {
    let (store, w) = scripted(Act::FailBefore).await;

    assert_eq!(w.append(vec![op("a")]).await.unwrap(), 1);
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["a"]);
}

/// `AlreadyExists` does not prove that the key exists. Moving on would leave a
/// gap, and readers stop at the first gap.
#[tokio::test(start_paused = true)]
async fn already_exists_without_an_object_does_not_advance() {
    let (store, w) = scripted(Act::FalseExists).await;

    assert_eq!(w.append(vec![op("a")]).await.unwrap(), 1);
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["a"]);
}

#[tokio::test(start_paused = true)]
async fn losing_a_position_moves_to_the_next_one() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let (a, b) = (writer(&store).await, writer(&store).await);

    assert_eq!(a.append(vec![op("a")]).await.unwrap(), 1);
    assert_eq!(b.append(vec![op("b")]).await.unwrap(), 2);
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["a", "b"]);
}

#[tokio::test(start_paused = true)]
async fn a_writer_far_behind_catches_up_without_a_put_per_position() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let (busy, idle) = (writer(&store).await, writer(&store).await);
    for i in 0..100 {
        busy.append(vec![op(i)]).await.unwrap();
    }
    store.clear_log();

    assert_eq!(idle.append(vec![op("late")]).await.unwrap(), 101);
    assert!(store.count(Op::Put, "/wal/") <= 3, "{} PUTs", store.count(Op::Put, "/wal/"));
}

#[tokio::test(start_paused = true)]
async fn a_write_landing_after_its_timeout_is_stored_once() {
    let (store, w) = scripted(Act::Late(Duration::from_millis(2_010))).await;

    assert_eq!(w.append(vec![op("a")]).await.unwrap(), 1);
    assert_eq!(w.append(vec![op("b")]).await.unwrap(), 2);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["a", "b"]);
}

#[tokio::test(start_paused = true)]
async fn exhausted_attempts_are_uncertain_and_the_position_is_reused() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;
    store.set(|op, key, _| if op == Op::Put && key.contains("/wal/") { Act::FailBefore } else { Act::Pass });
    assert!(matches!(w.append(vec![op("lost")]).await, Err(Error::Uncertain(_))));

    store.set(|_, _, _| Act::Pass);
    assert_eq!(w.append(vec![op("next")]).await.unwrap(), 1);
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["next"]);
}

/// The caller was told "unknown", and then the write arrived. The next batch must
/// neither overwrite it nor skip over a position that might have been empty.
#[tokio::test(start_paused = true)]
async fn an_uncertain_batch_that_lands_later_keeps_its_position() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;
    store.set(|op, key, _| match op {
        Op::Put if key.contains("/wal/") => Act::Late(Duration::from_secs(600)),
        _ => Act::Pass,
    });
    assert!(matches!(w.append(vec![op("zombie")]).await, Err(Error::Uncertain(_))));

    store.set(|_, _, _| Act::Pass);
    tokio::time::sleep(Duration::from_secs(900)).await;
    assert_eq!(w.append(vec![op("next")]).await.unwrap(), 2);
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["zombie", "next"]);
}

#[tokio::test(start_paused = true)]
async fn an_uncertain_batch_cannot_displace_its_successor() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;
    store.set(|op, key, _| match op {
        Op::Put if key.contains("/wal/") => Act::Late(Duration::from_secs(600)),
        _ => Act::Pass,
    });
    assert!(matches!(w.append(vec![op("zombie")]).await, Err(Error::Uncertain(_))));

    store.set(|_, _, _| Act::Pass);
    assert_eq!(w.append(vec![op("next")]).await.unwrap(), 1);
    tokio::time::sleep(Duration::from_secs(900)).await;
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["next"]);
}

#[tokio::test(start_paused = true)]
async fn a_stored_entry_is_not_acknowledged_until_the_floor_is_checked() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;
    store.set(|_, key, _| if key.ends_with("manifest.json") { Act::FailBefore } else { Act::Pass });

    assert!(matches!(w.append(vec![op("a")]).await, Err(Error::Uncertain(_))));

    store.set(|_, _, _| Act::Pass);
    assert_eq!(w.append(vec![op("b")]).await.unwrap(), 2);
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["a", "b"]);
}

#[tokio::test(start_paused = true)]
async fn a_stale_writer_landing_on_a_deleted_position_appends_again() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let (busy, stale) = (writer(&store).await, writer(&store).await);
    for i in 1..=5 {
        busy.append(vec![op(i)]).await.unwrap();
    }
    index_and_delete(&store.inner, 5);

    assert_eq!(stale.append(vec![op("stale")]).await.unwrap(), 6);
    assert_eq!(ids(&tail(&store, 5).await.unwrap()), ["stale"]);
}

/// The floor can also move between the PUT and the check that follows it.
#[tokio::test(start_paused = true)]
async fn the_floor_is_read_after_the_put_not_before() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let (busy, stale) = (writer(&store).await, writer(&store).await);
    for i in 1..=3 {
        busy.append(vec![op(i)]).await.unwrap();
    }
    let mut pending = true;
    store.set(move |op, key, inner| {
        if op == Op::Put && key.contains("/wal/") && std::mem::take(&mut pending) {
            index_and_delete(inner, 3);
        }
        Act::Pass
    });

    assert_eq!(stale.append(vec![op("stale")]).await.unwrap(), 4);
    assert_eq!(ids(&tail(&store, 3).await.unwrap()), ["stale"]);
}

/// Why `WAL_RETENTION` exists. Here cleanup ignores it: our entry is stored, a
/// newer delete of the same document is acknowledged, and both are indexed and
/// removed before we look at the floor. Appending again brings the document back.
/// Nothing the writer can see tells this apart from the stale writer above, so
/// whoever raises the floor has to wait.
#[tokio::test(start_paused = true)]
async fn cleanup_that_ignores_the_retention_can_undo_a_newer_write() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let (slow, other) = (writer(&store).await, writer(&store).await);
    store.set(|op, key, _| match op {
        Op::Get if key.ends_with("manifest.json") => Act::Late(Duration::from_secs(5)),
        _ => Act::Pass,
    });
    let upsert = tokio::spawn(async move { slow.append(vec![upsert("doc", "old")]).await });
    tokio::time::sleep(Duration::from_secs(1)).await;

    store.set(|_, _, _| Act::Pass);
    assert_eq!(other.append(vec![op("doc")]).await.unwrap(), 2, "the newer delete is acknowledged");
    index_and_delete(&store.inner, 2);

    assert_eq!(upsert.await.unwrap().unwrap(), 3);
    let after = tail(&store, 2).await.unwrap();
    assert!(matches!(&after[0].ops[..], [WalOp::Upsert(doc)] if doc.id == "doc"), "the document came back");
}

/// Below the floor there are two possibilities: the entry landed on a deleted
/// position, or it was indexed before we looked. After a long enough stall they
/// can't be told apart, and appending again could undo a newer write.
#[tokio::test(start_paused = true)]
async fn a_batch_stalled_past_the_retention_is_uncertain_not_repeated() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let slow = WalConfig { put_timeout: WAL_RETENTION * 2, ..cfg() };
    let w = WalWriter::open(store.clone(), ns(), slow).await.unwrap();
    let (mut stall, mut index) = (true, true);
    store.set(move |op, key, inner| {
        if op == Op::Put && key.contains("/wal/") && std::mem::take(&mut stall) {
            return Act::Late(WAL_RETENTION);
        }
        if op == Op::Get && key.ends_with("manifest.json") && std::mem::take(&mut index) {
            raise_floor(inner, 1);
        }
        Act::Pass
    });

    assert!(matches!(w.append(vec![op("a")]).await, Err(Error::Uncertain(_))));
    assert_eq!(w.append(vec![op("b")]).await.unwrap(), 2);
    assert_eq!(ids(&tail(&store, 1).await.unwrap()), ["b"], "the stalled batch must not appear twice");
}

#[tokio::test(start_paused = true)]
async fn a_restarted_writer_continues_after_the_last_entry() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;
    for i in 1..=40u64 {
        w.append(vec![op(i)]).await.unwrap();
    }
    drop(w);
    index_and_delete(&store.inner, 10);

    assert_eq!(writer(&store).await.append(vec![op("new")]).await.unwrap(), 41);
}

#[tokio::test(start_paused = true)]
async fn abandoned_appends_do_not_disturb_the_others() {
    let (store, w) = scripted(Act::Late(Duration::from_secs(1))).await;

    let abandoned = tokio::time::timeout(Duration::from_millis(100), w.append(vec![op("abandoned")])).await;
    assert!(abandoned.is_err(), "the append should still have been waiting");
    let acks = futures::future::join_all((0..5).map(|i| w.append(vec![op(i)]))).await;

    assert!(acks.iter().all(|a| *a.as_ref().unwrap() == 2));
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["abandoned", "0", "1", "2", "3", "4"]);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_last_clone_stops_the_commit_loop() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let before = Arc::strong_count(&store);
    let w = writer(&store).await;
    let clone = w.clone();
    drop(w);
    assert_eq!(clone.append(vec![op("a")]).await.unwrap(), 1, "a surviving clone keeps the loop alive");

    drop(clone);
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_eq!(Arc::strong_count(&store), before, "the task still holds the store");
}

#[tokio::test(start_paused = true)]
async fn a_corrupt_occupant_stops_the_writer_instead_of_being_skipped() {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;
    store.inner.put(&Path::from(ns().wal(1)), "garbage".into()).await.unwrap();

    let ops: Vec<WalOp> = vec![op("a")];
    assert!(matches!(w.append(ops).await, Err(Error::Corrupt(_))));
}
