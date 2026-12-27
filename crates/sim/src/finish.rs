//! What has to be true once the clients are done and the network is fine.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use coldseek_core::service::SearchService;

use crate::{
    documents,
    history::{Call, Key, Reply, Source, Version},
    store::{World, files},
    world::{Cluster, Server, healthy},
};

/// Client number of the final reads.
const CHECKER: usize = 99;

pub async fn finish(cluster: &Cluster, seed: u64) -> Vec<String> {
    let mut wrong = vec![];
    if cluster.world.manifest().is_none() {
        return wrong;
    }
    let first = healthy(&cluster.world, &cluster.plan, 90, seed);
    let before = agreed(cluster, &first, "before compacting", &mut wrong).await;
    wrong.extend(leftovers(&cluster.world).await);

    for (round, stage) in ["after compacting", "after compacting twice"].into_iter().enumerate() {
        if let Err(e) = first.engine.compact(&cluster.world.ns).await {
            wrong.push(format!("compacting undisturbed failed: {e}"));
        }
        let second = healthy(&cluster.world, &cluster.plan, 91 + round, seed ^ (round as u64 + 1));
        for server in [&first, &second] {
            let after = agreed(cluster, server, stage, &mut wrong).await;
            if after != before {
                wrong.push(format!("compacting changed the documents from {before:?} to {after:?}"));
            }
        }
    }
    // Whatever these went through, and however far they fell behind, they recover.
    for server in cluster.heal() {
        let after = agreed(cluster, &server, "on a server that was there all along", &mut wrong).await;
        if after != before {
            wrong.push(format!("server {} has {after:?} instead of {before:?}", server.number));
        }
    }
    match first.engine.stats(&cluster.world.ns).await {
        Ok(s) if s.wal_entries == 0 => {}
        other => wrong.push(format!("compacting left entries in the log: {other:?}")),
    }
    wrong.extend(leftovers(&cluster.world).await);
    wrong
}

/// Reads everything in every way there is. All of them must agree.
async fn agreed(cluster: &Cluster, server: &Server, stage: &str, wrong: &mut Vec<String>) -> BTreeMap<Key, Version> {
    let all: Vec<Key> = (0..cluster.plan.keys).collect();
    let mut by_id = BTreeMap::new();
    for &key in &all {
        by_id.extend(read(cluster, server, Source::Get, vec![key], stage, wrong).await);
    }
    for how in [Source::Text, Source::Vector, Source::Hybrid] {
        let found = read(cluster, server, how, all.clone(), stage, wrong).await;
        if found != by_id {
            wrong.push(format!("{stage}: {how:?} search finds {found:?}, but by id there is {by_id:?}"));
        }
    }
    for choice in 0..cluster.plan.keys.min(2) {
        let keys = documents::scope(Source::Filtered, cluster.plan.keys, choice);
        let found = read(cluster, server, Source::Filtered, keys.clone(), stage, wrong).await;
        let expected: BTreeMap<_, _> = by_id.iter().filter(|(k, _)| keys.contains(k)).map(|(&k, &v)| (k, v)).collect();
        if found != expected {
            wrong.push(format!("{stage}: a filtered search finds {found:?}, but by id there is {expected:?}"));
        }
    }
    match server.engine.stats(&cluster.world.ns).await {
        Ok(stats) if stats.documents == by_id.len() as u64 => {}
        other => wrong.push(format!("{stage}: stats say {other:?}, but there are {}", by_id.len())),
    }
    by_id
}

async fn read(
    cluster: &Cluster,
    server: &Server,
    how: Source,
    keys: Vec<Key>,
    stage: &str,
    wrong: &mut Vec<String>,
) -> BTreeMap<Key, Version> {
    match cluster.issue(CHECKER, server, Call::Read { how, keys }, 7, None).await {
        Reply::Found(docs) => docs,
        other => {
            wrong.push(format!("{stage}: reading by {how:?} without faults: {other}"));
            BTreeMap::new()
        }
    }
}

/// Nothing that is needed may be missing from the bucket.
async fn leftovers(world: &Arc<World>) -> Vec<String> {
    let Some(manifest) = world.manifest() else { return vec!["the manifest is gone".into()] };
    let objects: BTreeMap<String, u64> = world.listing().await.into_iter().collect();
    let mut wrong = vec![];
    for (key, size) in manifest.segments.iter().flat_map(files) {
        if objects.get(&key) != Some(&size) {
            wrong.push(format!("the manifest names {key} with {size} bytes, storage has {:?}", objects.get(&key)));
        }
    }
    let log: BTreeSet<u64> = objects.keys().filter_map(|k| world.position(k)).collect();
    let end = log.last().copied().unwrap_or(0).max(manifest.wal_indexed);
    let gaps: Vec<_> = (manifest.wal_floor..=end).filter(|seq| !log.contains(seq)).collect();
    if !gaps.is_empty() {
        wrong.push(format!("log entries {gaps:?} are missing, the floor is {}", manifest.wal_floor));
    }
    wrong
}

/// What was left in the bucket for no reason. It costs storage, nothing else.
#[derive(Default)]
pub struct Litter {
    pub problems: Vec<String>,
    /// Segment files that no manifest will ever name again.
    pub orphans: Vec<String>,
}

/// Compacts once more, by a server that keeps nothing back, and looks for what
/// should be gone now.
pub async fn litter(cluster: &Cluster, seed: u64) -> Litter {
    let (world, mut plan) = (&cluster.world, cluster.plan.clone());
    let Some(before) = world.manifest() else { return Litter::default() };
    (plan.engine.retire_grace, plan.engine.wal_keep) = (Duration::ZERO, 0);
    let engine = healthy(world, &plan, 93, !seed).engine;
    // Without anything new to index, compacting would do nothing at all.
    let swept = async {
        engine.delete(&world.ns, vec!["nobody".into()]).await?;
        engine.compact(&world.ns).await
    };
    if let Err(e) = swept.await {
        return Litter { problems: vec![format!("the last compaction failed: {e}")], orphans: vec![] };
    }
    let Some(after) = world.manifest() else { return Litter::default() };
    let objects: BTreeSet<String> = world.listing().await.into_iter().map(|(key, _)| key).collect();
    let retired = before.retired.iter().filter(|r| objects.contains(&r.key));
    let log = objects.iter().filter(|key| world.position(key).is_some_and(|seq| seq < after.wal_floor));
    let problems = retired
        .map(|r| format!("{} was retired, but never deleted", r.key))
        .chain(log.map(|key| format!("{key} is below the floor {}, but was never deleted", after.wal_floor)))
        .collect();
    let named: BTreeSet<String> = after
        .segments
        .iter()
        .flat_map(files)
        .map(|(key, _)| key)
        .chain(before.retired.into_iter().chain(after.retired).map(|r| r.key))
        .collect();
    let orphans = objects.into_iter().filter(|key| key.contains("/segments/") && !named.contains(key)).collect();
    Litter { problems, orphans }
}
