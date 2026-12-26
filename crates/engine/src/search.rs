//! The query path.
//!
//! Trip 1 reads vector codes and keyword postings, trip 2 the full vectors of the
//! best candidates, trip 3 the documents to show.
//!
//! Reads are strongly consistent without costing a fourth trip: the search runs
//! on the last known view while storage is checked for anything newer. Usually
//! nothing changed and the result stands. Otherwise it is thrown away and the
//! search runs again on the new view.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Instant,
};

use coldseek_core::{
    Document, Filter, Result, ScoredRow,
    service::{Mode, QueryTrace, SearchHit, SearchRequest, SearchResponse, StorageRead},
    types::normalized,
};
use coldseek_storage::TracedReader;
use coldseek_text::{CorpusStats, score_docs, tokenize};
use coldseek_vector::{SearchParams, dot};
use futures::future::try_join_all;
use roaring::RoaringBitmap;

use crate::{
    EngineConfig,
    docstore::StoredDoc,
    namespace::{NamespaceState, replaced},
    snapshot::{LiveSegment, Snapshot},
};

/// Candidates each ranking contributes to a hybrid result.
const FUSION_DEPTH: usize = 60;
const TRIPS: u32 = 3;
/// Stands in for a segment number when a hit comes from the WAL tail.
const TAIL: u32 = u32::MAX;

/// Segment position and row. Identifies a document within one snapshot.
type Key = (u32, u32);

struct Found {
    hits: Vec<SearchHit>,
    vectors_scanned: u64,
    wal_docs: u64,
}

pub async fn search(state: &NamespaceState, req: SearchRequest) -> Result<SearchResponse> {
    req.validate()?;
    let arrived = state.ticket();
    let started = Instant::now();
    let reader = state.cache.reader(req.fresh);

    let mut check = None;
    let found = match state.cached() {
        None => run(&*state.refresh(arrived).await?, &req, &reader, &state.cfg, 0).await?,
        Some(known) => {
            let refresh = async {
                let from = started.elapsed();
                let latest = state.refresh(arrived).await;
                (latest, from, started.elapsed())
            };
            let (speculative, (latest, from, to)) = futures::join!(run(&known, &req, &reader, &state.cfg, 0), refresh);
            let latest = latest?;
            check = Some(freshness_read(state, from.as_micros() as u64, to.as_micros() as u64));
            if Arc::ptr_eq(&known, &latest) {
                speculative?
            } else {
                run(&latest, &req, &reader, &state.cfg, TRIPS).await?
            }
        }
    };

    let mut reads = reader.reads();
    reads.extend(check);
    reads.sort_by_key(|r| (r.trip, r.start_us));
    Ok(SearchResponse { hits: found.hits, trace: trace(reads, started, found.vectors_scanned, found.wal_docs) })
}

/// The check runs beside trip 1. It reads the manifest, probes the next log
/// position, and confirms that position was never trimmed.
fn freshness_read(state: &NamespaceState, start_us: u64, end_us: u64) -> StorageRead {
    StorageRead {
        trip: 1,
        stage: "freshness".into(),
        key: state.ns.manifest(),
        requests: 3,
        bytes: 0,
        cache_hits: 0,
        start_us,
        took_us: end_us.saturating_sub(start_us),
    }
}

fn trace(reads: Vec<StorageRead>, started: Instant, vectors_scanned: u64, wal_docs_scanned: u64) -> QueryTrace {
    let mut trips: Vec<u32> = reads.iter().filter(|r| r.requests > 0).map(|r| r.trip).collect();
    trips.dedup();
    QueryTrace {
        total_us: started.elapsed().as_micros() as u64,
        round_trips: trips.len() as u32,
        bytes_fetched: reads.iter().map(|r| r.bytes).sum(),
        reads,
        vectors_scanned,
        wal_docs_scanned,
    }
}

async fn run(
    snap: &Snapshot,
    req: &SearchRequest,
    reader: &TracedReader,
    cfg: &EngineConfig,
    trips_before: u32,
) -> Result<Found> {
    let allow: Vec<Option<RoaringBitmap>> = snap.segments.iter().map(|s| allowed(s, req.filter.as_ref())).collect();
    let tail: Vec<&Document> =
        snap.tail_docs().filter(|d| req.filter.as_ref().is_none_or(|f| f.matches(&d.attrs))).collect();
    let depth = if req.mode == Mode::Hybrid { req.k.max(FUSION_DEPTH) } else { req.k };

    let vectors = async {
        if req.mode == Mode::Text {
            return Ok((Vec::new(), 0));
        }
        by_vector(snap, req, reader, cfg, &allow, &tail, depth, trips_before).await
    };
    let text = async {
        if req.mode == Mode::Vector {
            return Ok(Vec::new());
        }
        by_text(snap, &req.text, &reader.stage(trips_before + 1, "postings"), &allow, &tail, depth).await
    };
    let ((vectors, scanned), text) = futures::try_join!(vectors, text).map_err(replaced)?;

    let ranked: Vec<(Key, f32)> = match req.mode {
        Mode::Vector => vectors.clone(),
        Mode::Text => text.clone(),
        Mode::Hybrid => coldseek_text::fuse(&[keys(&vectors), keys(&text)]),
    };
    let top = &ranked[..ranked.len().min(req.k)];
    let docs = fetch(snap, &tail, top, &reader.stage(trips_before + 3, "docs")).await.map_err(replaced)?;
    let (vector_ranks, text_ranks) = (ranks(&vectors), ranks(&text));
    let hits = top
        .iter()
        .zip(docs)
        .map(|((key, score), d)| SearchHit {
            id: d.id,
            score: *score,
            title: d.title,
            text: d.text,
            attrs: d.attrs,
            vector_rank: vector_ranks.get(key).copied(),
            text_rank: text_ranks.get(key).copied(),
        })
        .collect();
    Ok(Found { hits, vectors_scanned: scanned, wal_docs: tail.len() as u64 })
}

/// Rows a search may return, or `None` when that is all of them.
fn allowed(segment: &LiveSegment, filter: Option<&Filter>) -> Option<RoaringBitmap> {
    match filter {
        Some(f) => Some(segment.open.filters.eval(f) - &segment.dead),
        None if segment.dead.is_empty() => None,
        None => {
            let mut all = RoaringBitmap::new();
            all.insert_range(0..segment.meta.rows);
            Some(all - &segment.dead)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn by_vector(
    snap: &Snapshot,
    req: &SearchRequest,
    reader: &TracedReader,
    cfg: &EngineConfig,
    allow: &[Option<RoaringBitmap>],
    tail: &[&Document],
    depth: usize,
    trips_before: u32,
) -> Result<(Vec<(Key, f32)>, u64)> {
    let query = normalized(req.vector.as_deref().unwrap_or_default(), snap.manifest.dim as usize)?;
    let codes = reader.stage(trips_before + 1, "codes");
    let rerank = reader.stage(trips_before + 2, "rerank");
    let per_segment = try_join_all(snap.segments.iter().zip(allow).map(|(s, allow)| {
        let probes = req.probes.unwrap_or_else(|| probes_for(cfg.default_probes, s.meta.rows, allow.as_ref()));
        let params = SearchParams { k: depth, probes, rerank: cfg.rerank };
        let (codes, rerank, query) = (&codes, &rerank, &query);
        async move { s.open.vectors.search(codes, rerank, query, &params, allow.as_ref()).await }
    }))
    .await?;
    let scanned = per_segment.iter().map(|h| h.scanned).sum();
    let in_tail = tail.iter().enumerate().map(|(i, d)| ((TAIL, i as u32), dot(&query, &d.vector)));
    let indexed = per_segment.iter().enumerate().flat_map(|(s, h)| tag(s, &h.hits));
    Ok((best(indexed.chain(in_tail).collect(), depth), scanned))
}

/// A filter spreads the best matches over more clusters, so fewer of them turn up
/// in each one probed. Probing more makes up for it, up to a limit on bytes read.
fn probes_for(base: usize, rows: u32, allow: Option<&RoaringBitmap>) -> usize {
    const MOST: f64 = 4.0;
    let Some(allow) = allow.filter(|a| !a.is_empty()) else { return base };
    let scarcity = f64::from(rows) / allow.len() as f64;
    (base as f64 * scarcity.cbrt().clamp(1.0, MOST)).round() as usize
}

async fn by_text(
    snap: &Snapshot,
    query: &str,
    reader: &TracedReader,
    allow: &[Option<RoaringBitmap>],
    tail: &[&Document],
    depth: usize,
) -> Result<Vec<(Key, f32)>> {
    let terms = tokenize(query);
    // Every unindexed document counts, filtered out or not, exactly as every
    // indexed one does. Otherwise a filter would change a document's score.
    let all_tail: Vec<(&str, &str)> = snap.tail_docs().map(pair).collect();
    let stats = snap
        .segments
        .iter()
        .fold(CorpusStats::of_docs(&terms, &all_tail), |acc, s| acc.merge(&s.open.text.stats(&terms)));
    let per_segment = try_join_all(
        snap.segments.iter().zip(allow).map(|(s, a)| s.open.text.search(reader, &terms, &stats, depth, a.as_ref())),
    )
    .await?;
    let pairs: Vec<(&str, &str)> = tail.iter().map(|d| pair(d)).collect();
    let in_tail = score_docs(&terms, &stats, &pairs);
    let matching = in_tail.iter().filter(|h| h.score > 0.0).map(|h| ((TAIL, h.row), h.score));
    let indexed = per_segment.iter().enumerate().flat_map(|(s, hits)| tag(s, hits));
    Ok(best(indexed.chain(matching).collect(), depth))
}

async fn fetch(
    snap: &Snapshot,
    tail: &[&Document],
    top: &[(Key, f32)],
    reader: &TracedReader,
) -> Result<Vec<StoredDoc>> {
    // Ordered, so that the same query makes its requests in the same order.
    let mut rows: BTreeMap<u32, Vec<(usize, u32)>> = BTreeMap::new();
    let mut out: Vec<Option<StoredDoc>> = vec![None; top.len()];
    for (i, ((segment, row), _)) in top.iter().enumerate() {
        if *segment == TAIL {
            out[i] = Some(stored(tail[*row as usize]));
        } else {
            rows.entry(*segment).or_default().push((i, *row));
        }
    }
    let fetched = try_join_all(rows.into_iter().map(|(segment, wanted)| async move {
        let ids: Vec<u32> = wanted.iter().map(|(_, row)| *row).collect();
        let docs = snap.segments[segment as usize].open.docs.fetch(reader, &ids).await?;
        Ok::<_, coldseek_core::Error>(wanted.into_iter().map(|(i, _)| i).zip(docs).collect::<Vec<_>>())
    }))
    .await?;
    for (i, doc) in fetched.into_iter().flatten() {
        out[i] = Some(doc);
    }
    Ok(out.into_iter().flatten().collect())
}

pub fn stored(d: &Document) -> StoredDoc {
    StoredDoc { id: d.id.clone(), title: d.title.clone(), text: d.text.clone(), attrs: d.attrs.clone() }
}

fn pair(d: &Document) -> (&str, &str) {
    (d.title.as_str(), d.text.as_str())
}

fn tag(segment: usize, hits: &[ScoredRow]) -> impl Iterator<Item = (Key, f32)> {
    hits.iter().map(move |h| ((segment as u32, h.row), h.score))
}

fn best(mut all: Vec<(Key, f32)>, depth: usize) -> Vec<(Key, f32)> {
    all.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    all.truncate(depth);
    all
}

fn keys(list: &[(Key, f32)]) -> Vec<Key> {
    list.iter().map(|(k, _)| *k).collect()
}

fn ranks(list: &[(Key, f32)]) -> HashMap<Key, u32> {
    list.iter().enumerate().map(|(i, (k, _))| (*k, i as u32 + 1)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tighter_filters_probe_more_clusters_up_to_a_limit() {
        let allow = |n: u32| (0..n).collect::<RoaringBitmap>();
        let probes = |n: u32| probes_for(32, 1_000_000, Some(&allow(n)));
        assert_eq!(probes_for(32, 1_000_000, None), 32);
        assert_eq!(probes(1_000_000), 32);
        assert!((60..80).contains(&probes(100_000)), "{}", probes(100_000));
        assert_eq!((probes(10_000), probes(10), probes(0)), (128, 128, 32));
    }
}
