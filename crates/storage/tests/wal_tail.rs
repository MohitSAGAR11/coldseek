//! A short tail hides acknowledged writes, so each way to get one is covered.

mod common;

use coldseek_core::{
    Error,
    wal::{BatchId, WalEntry},
};
use coldseek_storage::WalReader;
use common::*;
use object_store::{ObjectStoreExt, memory::InMemory, path::Path};

async fn filled(entries: u64) -> std::sync::Arc<ScriptStore> {
    let store = ScriptStore::passing();
    create_ns(&store).await;
    let w = writer(&store).await;
    for i in 1..=entries {
        w.append(vec![op(i)]).await.unwrap();
    }
    store
}

async fn put_raw(store: &InMemory, seq: u64, bytes: Vec<u8>) {
    store.put(&Path::from(ns().wal(seq)), bytes.into()).await.unwrap();
}

fn stray(seq: u64) -> Vec<u8> {
    WalEntry { id: BatchId { writer: 9, batch: 9 }, seq, ops: vec![op("stray")] }.encode().unwrap()
}

#[tokio::test(start_paused = true)]
async fn returns_everything_after_the_given_position_in_order() {
    let store = filled(50).await;
    let seqs: Vec<_> = tail(&store, 7).await.unwrap().iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (8..=50).collect::<Vec<_>>());
    assert!(tail(&store, 50).await.unwrap().is_empty());
    assert!(tail(&store, u64::MAX).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_idle_tail_costs_few_requests() {
    let store = filled(3).await;
    store.clear_log();
    WalReader::new(store.clone(), ns()).tail(3).await.unwrap();
    assert!(store.count(Op::Get, "") <= 3, "{} GETs", store.count(Op::Get, ""));
}

#[tokio::test(start_paused = true)]
async fn entries_beyond_a_missing_key_are_not_returned() {
    let store = filled(2).await;
    put_raw(&store.inner, 4, stray(4)).await;
    assert_eq!(ids(&tail(&store, 0).await.unwrap()), ["1", "2"]);
}

#[tokio::test(start_paused = true)]
async fn a_deleted_first_entry_is_a_conflict_not_an_empty_log() {
    let store = filled(5).await;
    index_and_delete(&store.inner, 5);
    assert!(matches!(tail(&store, 0).await, Err(Error::Conflict(_))));
    assert!(tail(&store, 5).await.unwrap().is_empty());
}

/// Cleanup runs between two GETs of one call: entry 1 is read, then 2 is gone.
/// Returning just entry 1 would pass for the whole log and hide 2 to 5.
#[tokio::test(start_paused = true)]
async fn entries_deleted_between_two_gets_are_a_conflict_not_a_short_log() {
    let store = filled(5).await;
    let second = ns().wal(2);
    let mut pending = true;
    store.set(move |op, key, inner| {
        if op == Op::Get && key == second && std::mem::take(&mut pending) {
            index_and_delete(inner, 5);
        }
        Act::Pass
    });

    let result = WalReader::new(store.clone(), ns()).tail(0).await;
    assert!(matches!(result, Err(Error::Conflict(_))), "{:?}", result.map(|e| ids(&e)));
}

/// A stale writer can leave an entry at a deleted position until it notices the
/// floor. The run then continues into live entries and ends ABOVE the floor, so
/// checking only the key that ended the run would accept the stray as entry 1
/// and hide the acknowledged write that used to be there.
#[tokio::test(start_paused = true)]
async fn a_stray_entry_at_a_deleted_position_is_a_conflict() {
    let store = filled(3).await;
    index_and_delete(&store.inner, 1);
    put_raw(&store.inner, 1, stray(1)).await;

    let result = tail(&store, 0).await;
    assert!(matches!(result, Err(Error::Conflict(_))), "{:?}", result.map(|e| ids(&e)));
    assert_eq!(ids(&tail(&store, 1).await.unwrap()), ["2", "3"]);
}

#[tokio::test(start_paused = true)]
async fn damaged_or_misplaced_entries_are_corrupt() {
    let store = filled(2).await;
    let mut bytes = stray(3);
    bytes[60] ^= 1;
    put_raw(&store.inner, 3, bytes).await;
    assert!(matches!(tail(&store, 0).await, Err(Error::Corrupt(_))));

    put_raw(&store.inner, 3, stray(7)).await;
    assert!(matches!(tail(&store, 0).await, Err(Error::Corrupt(_))));
}

#[tokio::test(start_paused = true)]
async fn a_failed_get_is_retried_and_never_read_as_the_end() {
    let store = filled(4).await;
    let third = ns().wal(3);
    let mut failures = 3;
    store.set(move |op, key, _| {
        if op == Op::Get && key == third && failures > 0 {
            failures -= 1;
            return Act::FailBefore;
        }
        Act::Pass
    });
    let entries = WalReader::new(store.clone(), ns()).tail(0).await.unwrap();
    assert_eq!(ids(&entries), ["1", "2", "3", "4"]);

    store.set(|op, key, _| if op == Op::Get && key.contains("/wal/") { Act::FailBefore } else { Act::Pass });
    assert!(matches!(WalReader::new(store.clone(), ns()).tail(0).await, Err(Error::Storage(_))));
}
