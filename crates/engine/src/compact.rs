//! Moves the WAL tail into a segment, merges small segments, and cleans up.
//!
//! Nothing here is visible until the manifest swap. If another server compacts
//! first, the swap fails and this attempt's files are discarded.

use std::{
    collections::HashSet,
    sync::{Arc, atomic::Ordering::Relaxed},
};

use coldseek_core::{Document, Error, FileRef, Manifest, Result, SegmentMeta, manifest::Retired};
use roaring::RoaringBitmap;

use crate::{
    EngineConfig, Env,
    namespace::NamespaceState,
    objects, raw,
    segment::{self, BuiltSegment},
    snapshot::{LiveSegment, Snapshot, build_tombstones},
};

/// Positions swept again below the old floor, in case an earlier cleanup died.
const WAL_RESWEEP: u64 = 256;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactReport {
    pub documents_written: u64,
    pub segments_merged: u32,
    pub wal_deleted: u64,
}

struct Plan<'a> {
    merge: Vec<&'a LiveSegment>,
    keep: Vec<&'a LiveSegment>,
}

pub async fn compact(state: &Arc<NamespaceState>) -> Result<CompactReport> {
    let _one_at_a_time = state.compacting.lock().await;
    let writes_seen = state.unindexed.load(Relaxed);
    let snap = state.latest().await?;
    let plan = plan(&snap, state);
    if snap.entries.is_empty() && plan.merge.is_empty() {
        return Ok(CompactReport::default());
    }

    let docs = match gather(state, &snap, &plan).await {
        Ok(docs) => docs,
        Err(e) => return Err(state.explain_missing(e, snap.manifest.epoch).await),
    };
    let documents_written = docs.len() as u64;
    let mut uploaded = Vec::new();
    let next = match prepare(state, &snap, &plan, docs, &mut uploaded).await {
        Ok(next) => next,
        Err(e) => {
            objects::delete_all(&state.store, uploaded).await;
            return Err(e);
        }
    };

    match state.manifests.swap(&next, &snap.version).await {
        Ok(_) => {}
        Err(e @ Error::Conflict(_)) => {
            discard_unreferenced(state, uploaded).await;
            return Err(e);
        }
        // The swap may have taken effect. Deleting now could destroy live data,
        // so leave the files: at worst they are unreferenced.
        Err(e) => return Err(e),
    }

    let from = snap.manifest.wal_floor.saturating_sub(WAL_RESWEEP).max(1);
    objects::delete_all(&state.store, (from..next.wal_floor).map(|seq| state.ns.wal(seq))).await;
    state.unindexed.fetch_sub(writes_seen, Relaxed);
    // Without this, a server that only writes would still count from the view it
    // had before, and compact again after a single write.
    if let Err(e) = state.latest().await {
        tracing::warn!(ns = state.ns.as_str(), error = %e, "compacted, but the new view didn't load");
    }
    Ok(CompactReport {
        documents_written,
        segments_merged: plan.merge.len() as u32,
        wal_deleted: next.wal_floor - snap.manifest.wal_floor,
    })
}

/// "Conflict" does not prove our swap failed. It may have succeeded with its
/// reply lost, and then been built upon by another server, whose manifest names
/// our files. So a file is deleted only if the current manifest doesn't use it.
/// A swap still in flight cannot land later, since the version it expects is gone.
pub async fn discard_unreferenced(state: &NamespaceState, uploaded: Vec<String>) {
    let Ok(Some((current, _))) = state.manifests.load().await else {
        return;
    };
    let in_use: HashSet<String> =
        current.segments.iter().flat_map(segment::keys).chain(current.retired.into_iter().map(|r| r.key)).collect();
    objects::delete_all(&state.store, uploaded.into_iter().filter(|key| !in_use.contains(key))).await;
}

/// Merges the smallest segments, as many as fit. Everything merged is in memory at
/// once, together with the tail.
fn plan<'a>(snap: &'a Snapshot, state: &NamespaceState) -> Plan<'a> {
    let live = |s: &LiveSegment| u64::from(s.meta.rows) - s.dead.len();
    let small = |s: &&LiveSegment| s.meta.raw.is_some() && live(s) <= mergeable(&state.cfg);
    let mut merge: Vec<&LiveSegment> = snap.segments.iter().filter(small).collect();
    if merge.len() < state.cfg.merge_fanin {
        merge.clear();
    }
    merge.sort_by_key(|s| live(s));
    let mut room = u64::from(state.cfg.merge_max_rows).saturating_sub(snap.tail_docs().len() as u64);
    let fitting = merge.iter().take_while(|s| {
        let left = room.checked_sub(live(s));
        room = left.unwrap_or(0);
        left.is_some()
    });
    merge.truncate(fitting.count());
    if merge.len() < state.cfg.merge_fanin.min(2) {
        merge.clear();
    }
    let merged: HashSet<&str> = merge.iter().map(|s| s.meta.id.as_str()).collect();
    let keep = snap.segments.iter().filter(|s| !merged.contains(s.meta.id.as_str())).collect();
    Plan { merge, keep }
}

/// The most rows a segment may have to be merged again. Two always fit.
pub fn mergeable(cfg: &EngineConfig) -> u64 {
    u64::from(cfg.merge_max_rows / 2)
}

/// Live documents from the tail and from every segment being merged.
async fn gather(state: &NamespaceState, snap: &Snapshot, plan: &Plan<'_>) -> Result<Vec<Document>> {
    let mut docs: Vec<Document> = snap.tail_docs().cloned().collect();
    let reader = state.cache.reader(true);
    for s in &plan.merge {
        let file = s.meta.raw.as_ref().ok_or_else(|| Error::corrupt("merging a segment without raw vectors"))?;
        let mut rows = RoaringBitmap::new();
        rows.insert_range(0..s.meta.rows);
        let rows: Vec<u32> = (rows - &s.dead).into_iter().collect();
        let (matrix, stored) = futures::try_join!(raw::read_all(&reader, file), s.open.docs.fetch(&reader, &rows))?;
        docs.extend(rows.iter().zip(stored).map(|(&row, d)| Document {
            id: d.id,
            vector: matrix.row(row as usize).to_vec(),
            title: d.title,
            text: d.text,
            attrs: d.attrs,
        }));
    }
    Ok(docs)
}

/// Uploads everything the next manifest needs. Records each key in `uploaded`.
async fn prepare(
    state: &NamespaceState,
    snap: &Snapshot,
    plan: &Plan<'_>,
    docs: Vec<Document>,
    uploaded: &mut Vec<String>,
) -> Result<Manifest> {
    let mut segments = Vec::new();
    let mut retired: Vec<String> = plan.merge.iter().flat_map(|s| segment::keys(&s.meta)).collect();
    for s in &plan.keep {
        if s.dead.len() == u64::from(s.meta.rows) {
            retired.extend(segment::keys(&s.meta));
            continue;
        }
        let (meta, replaced) = with_tombstones(state, s, uploaded).await?;
        segments.push(meta);
        retired.extend(replaced);
    }
    if !docs.is_empty() {
        let (dim, keep_raw) = (snap.manifest.dim as usize, docs.len() as u64 <= mergeable(&state.cfg));
        let built = build_off_thread(&state.env, docs, dim, keep_raw).await?;
        let meta = segment::upload(&state.store, &state.ns, state.env.random_id(), built, uploaded).await?;
        segments.push(meta);
    }

    let now = state.env.now_ms();
    let grace = state.cfg.retire_grace.as_millis() as u64;
    let (due, waiting): (Vec<Retired>, Vec<Retired>) =
        snap.manifest.retired.iter().cloned().partition(|r| now.saturating_sub(r.retired_at_ms) >= grace);
    objects::delete_all(&state.store, due.into_iter().map(|r| r.key)).await;

    let wal_indexed = snap.last_seq();
    Ok(Manifest {
        format: Manifest::FORMAT,
        epoch: snap.manifest.epoch + 1,
        dim: snap.manifest.dim,
        segments,
        wal_indexed,
        wal_floor: (wal_indexed + 1).saturating_sub(state.cfg.wal_keep).max(snap.manifest.wal_floor),
        writers: snap.writers.clone(),
        retired: waiting
            .into_iter()
            .chain(retired.into_iter().map(|key| Retired { key, retired_at_ms: now }))
            .collect(),
    })
}

/// Persists rows that died since the segment's last tombstone file.
async fn with_tombstones(
    state: &NamespaceState,
    s: &LiveSegment,
    uploaded: &mut Vec<String>,
) -> Result<(SegmentMeta, Option<String>)> {
    if s.dead == *s.tombstones {
        return Ok((s.meta.clone(), None));
    }
    let file = build_tombstones(&s.dead)?;
    let key = state.ns.segment_file(&s.meta.id, &format!("tombstones-{:032x}", state.env.random_id()));
    let meta = FileRef { key: key.clone(), len: file.bytes.len() as u64, hot_len: file.hot_len };
    uploaded.push(key.clone());
    objects::put(&state.store, &key, file.bytes).await?;
    let replaced = s.meta.tombstones.as_ref().map(|f| f.key.clone());
    Ok((SegmentMeta { tombstones: Some(meta), ..s.meta.clone() }, replaced))
}

pub async fn build_off_thread(env: &Env, docs: Vec<Document>, dim: usize, keep_raw: bool) -> Result<BuiltSegment> {
    env.off_thread(move || segment::build(docs, dim, keep_raw)).await
}

/// Runs in the background after enough writes. Losing a race is normal.
pub fn spawn(state: Arc<NamespaceState>) {
    tokio::spawn(async move {
        match compact(&state).await {
            Ok(report) => tracing::info!(ns = state.ns.as_str(), ?report, "compacted"),
            Err(Error::Conflict(_)) => tracing::debug!(ns = state.ns.as_str(), "another server compacted first"),
            Err(e) => tracing::error!(ns = state.ns.as_str(), error = %e, "compaction failed"),
        }
    });
}
