mod common;

use std::sync::Arc;
use std::time::Duration;

use coldseek_core::{Error, Manifest};
use coldseek_storage::ManifestStore;
use common::*;
use object_store::{ObjectStoreExt, path::Path};
use tokio::time::Instant;

fn store_with(act: Act) -> Arc<ScriptStore> {
    let mut act = Some(act);
    ScriptStore::new(move |op, _, _| if op == Op::Put { act.take().unwrap_or(Act::Pass) } else { Act::Pass })
}
fn manifests(store: &Arc<ScriptStore>) -> ManifestStore {
    ManifestStore::new(store.clone(), ns())
}
/// A successor to `m` that no other caller would produce.
fn next(m: &Manifest, dim: u32) -> Manifest {
    Manifest { epoch: m.epoch + 1, dim, ..m.clone() }
}

#[tokio::test(start_paused = true)]
async fn create_load_and_swap_round_trip() {
    let m = manifests(&ScriptStore::passing());
    assert!(m.load().await.unwrap().is_none());

    let first = Manifest::empty(8);
    let v1 = m.create(&first).await.unwrap();
    let second = next(&first, 8);
    let v2 = m.swap(&second, &v1).await.unwrap();
    assert_eq!(m.load().await.unwrap().unwrap().0, second);
    m.swap(&next(&second, 8), &v2).await.expect("the returned version must be usable");
}

#[tokio::test(start_paused = true)]
async fn creating_twice_conflicts() {
    let m = manifests(&ScriptStore::passing());
    m.create(&Manifest::empty(8)).await.unwrap();
    assert!(matches!(m.create(&Manifest::empty(8)).await, Err(Error::Conflict(_))));
}

#[tokio::test(start_paused = true)]
async fn swapping_a_stale_version_conflicts_and_changes_nothing() {
    let m = manifests(&ScriptStore::passing());
    let first = Manifest::empty(8);
    let v1 = m.create(&first).await.unwrap();
    let winner = next(&first, 1);
    m.swap(&winner, &v1).await.unwrap();

    assert!(matches!(m.swap(&next(&first, 2), &v1).await, Err(Error::Conflict(_))));
    assert_eq!(m.load().await.unwrap().unwrap().0, winner);
}

#[tokio::test(start_paused = true)]
async fn lost_replies_are_recognised_as_success() {
    let store = store_with(Act::FailAfter);
    let m = manifests(&store);
    let first = Manifest::empty(8);
    let v1 = m.create(&first).await.unwrap();

    let mut act = Some(Act::FailAfter);
    store.set(move |op, _, _| if op == Op::Put { act.take().unwrap_or(Act::Pass) } else { Act::Pass });
    let second = next(&first, 8);
    let v2 = m.swap(&second, &v1).await.unwrap();
    m.swap(&next(&second, 8), &v2).await.expect("the version read back must be usable");
}

#[tokio::test(start_paused = true)]
async fn a_false_conflict_is_not_believed_when_creating() {
    let m = manifests(&store_with(Act::FalseExists));
    m.create(&Manifest::empty(8)).await.unwrap();
    assert!(m.load().await.unwrap().is_some());
}

/// Our swap may have won and then been replaced. Calling that a conflict would
/// invite the caller to delete segment files the live manifest still uses.
#[tokio::test(start_paused = true)]
async fn a_lost_reply_followed_by_another_swap_is_uncertain() {
    let store = ScriptStore::passing();
    let m = manifests(&store);
    let first = Manifest::empty(8);
    let v1 = m.create(&first).await.unwrap();
    let mut puts = 0;
    store.set(move |op, _, inner| {
        if op == Op::Put {
            puts += 1;
            return Act::FailAfter;
        }
        if puts == 1 {
            puts += 1;
            raise_floor(inner, 1);
        }
        Act::Pass
    });

    assert!(matches!(m.swap(&next(&first, 8), &v1).await, Err(Error::Uncertain(_))));
}

/// `create` has the same trap: ours was created, then a swap replaced it.
#[tokio::test(start_paused = true)]
async fn a_lost_create_followed_by_a_swap_is_uncertain() {
    let store = ScriptStore::passing();
    let mut created = false;
    store.set(move |op, _, inner| match op {
        Op::Put => {
            created = true;
            Act::FailAfter
        }
        _ => {
            if std::mem::take(&mut created) {
                raise_floor(inner, 1);
            }
            Act::Pass
        }
    });
    assert!(matches!(manifests(&store).create(&Manifest::empty(8)).await, Err(Error::Uncertain(_))));
}

/// The other direction: every answer was definite, so it is a conflict even when
/// the winner wrote exactly what we wanted to write.
#[tokio::test(start_paused = true)]
async fn a_definite_refusal_is_a_conflict_even_if_the_contents_match() {
    let m = manifests(&ScriptStore::passing());
    let first = Manifest::empty(8);
    let v1 = m.create(&first).await.unwrap();
    m.swap(&next(&first, 8), &v1).await.unwrap();
    assert!(matches!(m.swap(&next(&first, 8), &v1).await, Err(Error::Conflict(_))));
}

#[tokio::test(start_paused = true)]
async fn a_swap_landing_after_its_timeout_is_not_a_conflict_with_itself() {
    let store = ScriptStore::passing();
    let m = manifests(&store);
    let first = Manifest::empty(8);
    let v1 = m.create(&first).await.unwrap();
    let mut act = Some(Act::Late(Duration::from_millis(10_050)));
    store.set(move |op, _, _| if op == Op::Put { act.take().unwrap_or(Act::Pass) } else { Act::Pass });

    let second = next(&first, 8);
    m.swap(&second, &v1).await.unwrap();
    assert_eq!(m.load().await.unwrap().unwrap().0, second);
}

#[tokio::test(start_paused = true)]
async fn failures_back_off_and_finally_are_uncertain() {
    let store = ScriptStore::passing();
    let m = manifests(&store);
    let first = Manifest::empty(8);
    let v1 = m.create(&first).await.unwrap();
    store.clear_log();
    store.set(|op, _, _| if op == Op::Put { Act::FailBefore } else { Act::Pass });

    let started = Instant::now();
    assert!(matches!(m.swap(&next(&first, 8), &v1).await, Err(Error::Uncertain(_))));

    let puts = store.count(Op::Put, "manifest") as u32;
    assert!(puts > 1);
    assert!(started.elapsed() > Duration::from_secs(1) * (puts - 1) / 2, "R2 allows about one write a second");
}

#[tokio::test(start_paused = true)]
async fn racing_swaps_each_take_effect_exactly_once() {
    const RACERS: u32 = 12;
    let store = ScriptStore::passing();
    create_ns(&store).await;

    let race = (1..=RACERS).map(|racer| {
        let m = manifests(&store);
        tokio::spawn(async move {
            loop {
                let (current, version) = m.load().await.unwrap().unwrap();
                match m.swap(&next(&current, racer), &version).await {
                    Ok(_) => return,
                    Err(Error::Conflict(_)) => tokio::task::yield_now().await,
                    Err(e) => panic!("{e}"),
                }
            }
        })
    });
    for r in futures::future::join_all(race).await {
        r.unwrap();
    }
    assert_eq!(manifests(&store).load().await.unwrap().unwrap().0.epoch, u64::from(1 + RACERS));
}

/// Deleting an entry that no segment contains loses an acknowledged write.
#[tokio::test(start_paused = true)]
async fn a_floor_above_the_indexed_prefix_is_rejected() {
    let m = manifests(&ScriptStore::passing());
    let bad = Manifest { wal_indexed: 4, wal_floor: 6, ..Manifest::empty(8) };
    assert!(matches!(m.create(&bad).await, Err(Error::InvalidInput(_))));
    m.create(&Manifest { wal_floor: 5, ..bad }).await.unwrap();
}

/// A single changed digit still parses as JSON, so only a checksum catches it.
#[tokio::test(start_paused = true)]
async fn a_damaged_manifest_is_corrupt() {
    let store = ScriptStore::passing();
    let m = manifests(&store);
    m.create(&Manifest { wal_indexed: 5, wal_floor: 5, ..Manifest::empty(8) }).await.unwrap();
    let key = Path::from(ns().manifest());
    let text = String::from_utf8(store.inner.get(&key).await.unwrap().bytes().await.unwrap().to_vec()).unwrap();

    let damaged = text.replace("\"wal_floor\":5", "\"wal_floor\":4");
    assert_ne!(damaged, text);
    for bytes in [damaged, "{}".into(), String::new()] {
        store.inner.put(&key, bytes.into()).await.unwrap();
        assert!(matches!(m.load().await, Err(Error::Corrupt(_))));
    }
}
