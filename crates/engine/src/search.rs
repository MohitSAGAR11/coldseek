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
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Instant,
};

use coldseek_core::{
    Document, Filter, Result, ScoredRow,
    service::{Mode, QueryTrace, SearchHit, SearchRequest, SearchResponse, StorageRead},
    types::normalized,
};
use coldseek_storage::TracedReader;
use coldseek_text::{CorpusStats, TextHits, titles_first, tokenize};
use coldseek_vector::{SearchParams, dot};
use futures::future::try_join_all;
use roaring::RoaringBitmap;

use crate::{
    EngineConfig,
    docstore::StoredDoc,
    namespace::NamespaceState,
    snapshot::{LiveSegment, Snapshot},
    tail_text::TailText,
};

/// Candidates each ranking contributes to a hybrid result, or more if more
/// results are wanted.
pub const FUSION_DEPTH: usize = 60;
const TRIPS: u32 = 3;
/// Trips used by `NamespaceState::refresh` to find and open the indexes.
const OPEN_TRIPS: u32 = 2;
/// Stands in for a segment number when a hit comes from the WAL tail.
const TAIL: u32 = u32::MAX;

/// Segment position and row. Identifies a document within one snapshot.
type Key = (u32, u32);

struct Found {
    hits: Vec<SearchHit>,
    vectors_scanned: u64,
    wal_docs: u64,
}

pub async fn search(state: &Arc<NamespaceState>, req: SearchRequest) -> Result<SearchResponse> {
    req.validate()?;
    let arrived = state.ticket();
    let started = Instant::now();
    let reader = state.cache.reader(req.fresh);

    // Steps taken before the search that counts, and those running beside it.
    let (found, before, beside) = match state.cached() {
        None => {
            let latest = state.refresh(arrived, &reader).await?;
            (run(state, &latest.snapshot, &req, &reader, OPEN_TRIPS).await?, (OPEN_TRIPS, latest.steps), 0)
        }
        Some(known) => {
            let speculative = run(state, &known, &req, &reader, 0);
            let (speculative, latest) = futures::join!(speculative, state.refresh(arrived, &reader));
            let latest = latest?;
            if Arc::ptr_eq(&known, &latest.snapshot) {
                (speculative?, (0, 0), latest.steps)
            } else {
                (run(state, &latest.snapshot, &req, &reader, TRIPS).await?, (TRIPS, latest.steps), 0)
            }
        }
    };
    let reads = reader.reads();
    let round_trips = before.1 + beside.max(own_trips(&reads, before.0));
    let trace = QueryTrace {
        total_us: started.elapsed().as_micros() as u64,
        round_trips,
        bytes_fetched: reads.iter().map(|r| r.bytes).sum(),
        reads,
        vectors_scanned: found.vectors_scanned,
        wal_docs_scanned: found.wal_docs,
    };
    Ok(SearchResponse { hits: found.hits, trace })
}

/// Trips after `offset` in which the search itself had to go to storage.
fn own_trips(reads: &[StorageRead], offset: u32) -> u32 {
    let own = |r: &&StorageRead| r.trip > offset && r.requests > 0 && !matches!(&*r.stage, "freshness" | "open");
    let trips: BTreeSet<u32> = reads.iter().filter(own).map(|r| r.trip).collect();
    trips.len() as u32
}

async fn run(
    state: &NamespaceState,
    snap: &Arc<Snapshot>,
    req: &SearchRequest,
    reader: &TracedReader,
    trips_before: u32,
) -> Result<Found> {
    match find(state, snap, req, reader, trips_before).await {
        Ok(found) => Ok(found),
        Err(e) => Err(state.explain_missing(e, snap.manifest.epoch).await),
    }
}

async fn find(
    state: &NamespaceState,
    snap: &Arc<Snapshot>,
    req: &SearchRequest,
    reader: &TracedReader,
    trips_before: u32,
) -> Result<Found> {
    let allow: Vec<Option<RoaringBitmap>> = snap.segments.iter().map(|s| allowed(s, req.filter.as_ref())).collect();
    let matches = |d: &Document| req.filter.as_ref().is_none_or(|f| f.matches(&d.attrs));
    let tail: RoaringBitmap = (0u32..).zip(snap.tail_docs()).filter(|(_, d)| matches(d)).map(|(i, _)| i).collect();
    let depth = if req.mode == Mode::Hybrid { req.k.max(FUSION_DEPTH) } else { req.k };

    let vectors = async {
        if req.mode == Mode::Text {
            return Ok((Vec::new(), 0));
        }
        by_vector(snap, req, reader, &state.cfg, &allow, &tail, depth, trips_before).await
    };
    let text = async {
        if req.mode == Mode::Vector {
            return Ok((Vec::new(), Vec::new()));
        }
        let unindexed = snap.tail_text(&state.env).await?;
        by_text(snap, unindexed, &req.text, &reader.stage(trips_before + 1, "postings"), &allow, &tail, depth).await
    };
    let ((vectors, scanned), (text, titled)) = futures::try_join!(vectors, text)?;

    let ranked: Vec<(Key, f32)> = match req.mode {
        Mode::Vector => vectors.clone(),
        Mode::Text => text.clone(),
        Mode::Hybrid => coldseek_text::fuse_scores(&vectors, &text, depth, coldseek_text::TEXT_SHARE),
    };
    let ranked = titles_first(&titled, ranked);
    let top = &ranked[..ranked.len().min(req.k)];
    let docs = fetch(snap, top, &reader.stage(trips_before + 3, "docs")).await?;
    let (vector_ranks, text_ranks) = (ranks(&vectors), ranks(&titles_first(&titled, text)));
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
    Ok(Found { hits, vectors_scanned: scanned, wal_docs: tail.len() })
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
    tail: &RoaringBitmap,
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
    let in_tail = tail.iter().map(|i| ((TAIL, i), dot(&query, &snap.tail_doc(i as usize).vector)));
    let indexed = (0..).zip(&per_segment).flat_map(|(segment, h)| tag(segment, &h.hits));
    Ok((best(indexed.chain(in_tail).collect(), depth), scanned))
}

/// A filter spreads the best matches over more clusters, so fewer of them turn up
/// in each one probed. Probing more makes up for it, up to a limit on bytes read.
/// On a million papers, 32 clusters gave a recall@10 of 0.95 without a filter. With one
/// that permits 9% or 1%, that took 128.
fn probes_for(base: usize, rows: u32, allow: Option<&RoaringBitmap>) -> usize {
    const MOST: f64 = 4.0;
    let Some(allow) = allow.filter(|a| !a.is_empty()) else { return base };
    let scarcity = f64::from(rows) / allow.len() as f64;
    (base as f64 * scarcity.sqrt().clamp(1.0, MOST)).round() as usize
}

/// The best documents by keywords, and those whose title is the query.
async fn by_text(
    snap: &Snapshot,
    unindexed: Option<&TailText>,
    query: &str,
    reader: &TracedReader,
    allow: &[Option<RoaringBitmap>],
    tail: &RoaringBitmap,
    depth: usize,
) -> Result<(Vec<(Key, f32)>, Vec<(Key, f32)>)> {
    let terms = tokenize(query);
    // Every document counts, filtered out or not. Otherwise a filter would change
    // the score of the documents that pass it.
    let of_tail = unindexed.map(|t| t.index.stats(&terms)).unwrap_or_default();
    let stats = snap.segments.iter().fold(of_tail, |acc: CorpusStats, s| acc.merge(&s.open.text.stats(&terms)));
    let per_segment = try_join_all(
        snap.segments.iter().zip(allow).map(|(s, a)| s.open.text.search(reader, &terms, &stats, depth, a.as_ref())),
    )
    .await?;
    let in_tail = match unindexed {
        Some(t) => t.index.search(&t.file, &terms, &stats, depth, Some(tail)).await?,
        None => TextHits::default(),
    };
    let merge = |list: fn(&TextHits) -> &[ScoredRow]| {
        let indexed = (0..).zip(&per_segment).flat_map(|(segment, hits)| tag(segment, list(hits)));
        best(indexed.chain(tag(TAIL, list(&in_tail))).collect(), depth)
    };
    Ok((merge(|hits| &hits.ranked), merge(|hits| &hits.titled)))
}

async fn fetch(snap: &Snapshot, top: &[(Key, f32)], reader: &TracedReader) -> Result<Vec<StoredDoc>> {
    // Ordered, so that the same query makes its requests in the same order.
    let mut rows: BTreeMap<u32, Vec<(usize, u32)>> = BTreeMap::new();
    let mut out: Vec<Option<StoredDoc>> = vec![None; top.len()];
    for (i, ((segment, row), _)) in top.iter().enumerate() {
        if *segment == TAIL {
            out[i] = Some(stored(snap.tail_doc(*row as usize)));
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

fn tag(segment: u32, hits: &[ScoredRow]) -> impl Iterator<Item = (Key, f32)> {
    hits.iter().map(move |h| ((segment, h.row), h.score))
}

fn best(mut all: Vec<(Key, f32)>, depth: usize) -> Vec<(Key, f32)> {
    all.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    all.truncate(depth);
    all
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
        assert!((95..110).contains(&probes(100_000)), "{}", probes(100_000));
        assert_eq!((probes(10_000), probes(10), probes(0)), (128, 128, 32));
    }
}
