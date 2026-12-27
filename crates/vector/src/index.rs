//! Opens a vector file and searches it in two storage round trips.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::Range;

use bytes::Bytes;
use coldseek_core::{BlobReader, Error, FileRef, HotRegion, Result, ScoredRow, container::kind};
use roaring::RoaringBitmap;

use crate::builder::is_unit;
use crate::layout::{self, CodeBlock, RerankQuery, Shape, corrupt};
use crate::rabitq::QueryCode;
use crate::rotation::Rotation;
use crate::simd::dot_f32;
use crate::topk::TopK;
use crate::{SearchParams, VectorHits};

/// Clusters are ranked by `<q, c> - weight * |c|^2`. A weight of 0.5 would rank by
/// distance, and 0 would ignore how spread out a cluster is. Halfway between them
/// beat both on 100k papers: reading 4% of the rows, it reached 91.6% of the true
/// top ten, against 90.2% and 90.6%.
const CENTROID_LENGTH_WEIGHT: f32 = 0.25;
/// Under a filter, clusters gain this times the logarithm of how many of their rows
/// are permitted. Each costs the same to read, however few rows of it can match. Of
/// 0.01 to 0.08, this was best for filters that permit 10%, 1% and 0.1% of a million
/// papers. With 128 clusters probed it raised recall from 0.90 to 0.95 for the first.
const PERMITTED_WEIGHT: f32 = 0.02;
/// Rows reranked for each one returned, when `SearchParams::rerank` is less. Returning
/// 100, recall at 100 was 0.79 with one, 0.93 with two and 0.94 with four.
const CANDIDATES_PER_RESULT: usize = 2;

#[derive(Debug, Clone)]
struct ClusterEntry {
    rows: Range<u32>,
    /// Rows of other clusters with a second code in this one.
    guests: u32,
    crc: u32,
    /// Where its code block starts, counted from the first one.
    codes_at: u64,
    /// Squared length of the centroid.
    norm: f32,
}

/// The in-memory part of the index: centroids and cluster locations.
pub struct VectorIndex {
    key: String,
    shape: Shape,
    rotation: Rotation,
    centroids: Vec<f32>,
    clusters: Vec<ClusterEntry>,
    codes_at: u64,
    int8_at: u64,
}

/// A cluster chosen for scanning.
struct Probe {
    cluster: usize,
    /// `<centroid, query>`.
    dot: f32,
    /// `|query - centroid|`.
    distance: f32,
}

impl VectorIndex {
    /// Reads the hot region and nothing else.
    pub async fn open(reader: &dyn BlobReader, file: &FileRef) -> Result<Self> {
        let hot = HotRegion::parse(kind::VECTORS, reader.read_range(&file.key, 0..file.hot_len).await?)?;
        let shape = Shape::from_bytes(&hot.section(layout::TAG_META)?)?;
        let rotation = Rotation::from_bytes(shape.dim, &hot.section(layout::TAG_ROTATION)?)?;
        let centroids = layout::f32s(&hot.section(layout::TAG_CENTROIDS)?);
        let (clusters, codes_len) = read_clusters(&shape, &centroids, &hot.section(layout::TAG_CLUSTERS)?)?;
        let (codes, int8) = (hot.cold_range(layout::TAG_CODES)?, hot.cold_range(layout::TAG_INT8)?);
        let expected = (codes_len, shape.record_start(shape.rows), file.len);
        if (codes.end - codes.start, int8.end - int8.start, int8.end) != expected {
            return Err(corrupt("file size does not match its header"));
        }
        Ok(Self {
            key: file.key.clone(),
            shape,
            rotation,
            centroids,
            clusters,
            codes_at: codes.start,
            int8_at: int8.start,
        })
    }

    pub fn clusters(&self) -> usize {
        self.clusters.len()
    }

    pub fn memory_bytes(&self) -> usize {
        size_of::<Self>()
            + self.key.capacity()
            + self.rotation.memory_bytes()
            + self.centroids.capacity() * size_of::<f32>()
            + self.clusters.capacity() * size_of::<ClusterEntry>()
    }

    /// Exactly two `read_ranges` calls: `codes` for the probed clusters, then
    /// `rerank` for the survivors. Separate readers let the engine label them.
    /// `allow` holds permitted rows. Clusters with none are skipped without
    /// being read, and don't count towards `probes`. When nothing at all can
    /// match, no read is made.
    pub async fn search(
        &self,
        codes: &dyn BlobReader,
        rerank: &dyn BlobReader,
        query: &[f32],
        params: &SearchParams,
        allow: Option<&RoaringBitmap>,
    ) -> Result<VectorHits> {
        if self.shape.rows == 0 || params.k == 0 {
            return Ok(VectorHits::default());
        }
        if query.len() != self.shape.dim || !is_unit(query) {
            return Err(Error::invalid(format!("query must be a unit vector of {} dimensions", self.shape.dim)));
        }
        let probes = self.choose_clusters(query, params.probes, allow);
        if probes.is_empty() {
            return Ok(VectorHits::default());
        }
        let ranges: Vec<_> = probes.iter().map(|p| self.code_range(p.cluster)).collect();
        let blocks = read(codes, &self.key, &ranges).await?;
        let rotated = self.rotation.apply(query);
        let (survivors, scanned) = self.scan(&rotated, params, allow, &probes, &blocks)?;

        let ranges: Vec<_> = survivors.iter().map(|row| self.record_range(*row)).collect();
        let records = read(rerank, &self.key, &ranges).await?;
        let hits = self.rerank(query, &rotated, params.k, &survivors, &records)?;
        Ok(VectorHits { hits, scanned })
    }

    /// The `probes` most promising clusters that hold at least one permitted row of
    /// their own. Guests don't count: they are permitted in their own cluster too.
    fn choose_clusters(&self, query: &[f32], probes: usize, allow: Option<&RoaringBitmap>) -> Vec<Probe> {
        let query_norm = dot_f32(query, query);
        let scored = self.centroids.chunks_exact(self.shape.dim).zip(&self.clusters).enumerate();
        let mut best: BinaryHeap<Promise> = scored
            .filter_map(|(cluster, (centroid, entry))| {
                let bonus = match allow.map(|a| a.range_cardinality(entry.rows.clone())) {
                    Some(0) => return None,
                    Some(permitted) => PERMITTED_WEIGHT * (permitted as f32).ln(),
                    None => 0.0,
                };
                let dot = dot_f32(query, centroid);
                Some(Promise { cluster, dot, score: dot - CENTROID_LENGTH_WEIGHT * entry.norm + bonus })
            })
            .collect();
        std::iter::from_fn(|| best.pop())
            .take(probes.max(1))
            .map(|p| {
                let squared = query_norm + self.clusters[p.cluster].norm - 2.0 * p.dot;
                Probe { cluster: p.cluster, dot: p.dot, distance: squared.max(0.0).sqrt() }
            })
            .collect()
    }

    /// Estimates every permitted row of the probed clusters. Returns the rows worth
    /// reranking, in file order, and how many codes were looked at.
    fn scan(
        &self,
        rotated: &[f32],
        params: &SearchParams,
        allow: Option<&RoaringBitmap>,
        probes: &[Probe],
        blocks: &[Bytes],
    ) -> Result<(Vec<u32>, u64)> {
        let code = QueryCode::new(rotated);
        let read = ProbedRows::new(probes.iter().map(|p| self.clusters[p.cluster].rows.clone()));
        // Ranked by the highest score each row could plausibly have.
        let mut hopeful = TopK::new(params.rerank.max(params.k.saturating_mul(CANDIDATES_PER_RESULT)));
        let mut lowest = TopK::new(params.k);
        let mut scanned = 0;
        for (probe, bytes) in probes.iter().zip(blocks) {
            let entry = &self.clusters[probe.cluster];
            let own = entry.rows.len();
            let block = CodeBlock::parse(bytes, &self.shape, entry.crc, own, entry.guests as usize)?;
            let positions = allow.map(|a| permitted(a, entry, &block));
            let projections = code.project(&block.codes(positions.as_deref()));
            for (i, projection) in projections.iter().enumerate() {
                let position = positions.as_ref().map_or(i, |p| p[i] as usize);
                let factors = block.factors(position);
                let estimate = factors.estimate(probe.dot, *projection);
                let error = factors.error * probe.distance;
                let (high, low) = (estimate + error, estimate - error);
                // Few rows get past this. Leaving their `low` out as well can only
                // lower the floor below, which keeps more rows, not fewer.
                if !hopeful.wants(high) {
                    continue;
                }
                let guest = position.checked_sub(own).map(|i| block.guest(i));
                if guest.is_some_and(|row| read.contains(row)) {
                    continue; // Scored in its own cluster.
                }
                let row = guest.unwrap_or(entry.rows.start + position as u32);
                hopeful.push(ScoredRow { row, score: high });
                lowest.push(ScoredRow { row, score: low });
            }
            scanned += projections.len() as u64;
        }
        // k rows very likely score at least this much, so rows that cannot are out.
        let floor = lowest.floor().unwrap_or(f32::NEG_INFINITY);
        let mut survivors: Vec<u32> =
            hopeful.into_sorted().iter().filter(|r| r.score >= floor).map(|r| r.row).collect();
        survivors.sort_unstable();
        Ok((survivors, scanned))
    }

    fn rerank(
        &self,
        query: &[f32],
        rotated: &[f32],
        k: usize,
        survivors: &[u32],
        records: &[Bytes],
    ) -> Result<Vec<ScoredRow>> {
        let rotated = RerankQuery::new(rotated);
        let mut best = TopK::new(k);
        for (row, record) in survivors.iter().zip(records) {
            let cluster = self.clusters.partition_point(|c| c.rows.end <= *row);
            let centroid = &self.centroids[cluster * self.shape.dim..(cluster + 1) * self.shape.dim];
            best.push(ScoredRow { row: *row, score: dot_f32(query, centroid) + rotated.dot(*row, record)? });
        }
        Ok(best.into_sorted())
    }

    fn code_range(&self, cluster: usize) -> Range<u64> {
        let entry = &self.clusters[cluster];
        let start = self.codes_at + entry.codes_at;
        start..start + self.shape.code_block_len(entry.rows.len(), entry.guests as usize) as u64
    }

    fn record_range(&self, row: u32) -> Range<u64> {
        let start = |row| self.int8_at + self.shape.record_start(row);
        start(row as usize)..start(row as usize + 1)
    }
}

/// Returns the clusters and the total length of their code blocks.
fn read_clusters(shape: &Shape, centroids: &[f32], table: &[u8]) -> Result<(Vec<ClusterEntry>, u64)> {
    if centroids.len() != shape.clusters * shape.dim || table.len() != shape.clusters * 12 {
        return Err(corrupt("cluster table has the wrong size"));
    }
    let (entries, _) = table.as_chunks::<12>();
    let mut clusters = Vec::with_capacity(shape.clusters);
    let (mut first, mut codes_at) = (0u32, 0u64);
    for (entry, centroid) in entries.iter().zip(centroids.chunks_exact(shape.dim.max(1))) {
        let [rows, guests, crc] = layout::u32s(entry)[..] else { return Err(corrupt("cluster table")) };
        let overflow = || corrupt("cluster sizes overflow");
        let end = first.checked_add(rows).ok_or_else(overflow)?;
        clusters.push(ClusterEntry { rows: first..end, guests, crc, codes_at, norm: dot_f32(centroid, centroid) });
        first = end;
        let len = shape.code_block_len(rows as usize, guests as usize) as u64;
        codes_at = codes_at.checked_add(len).ok_or_else(overflow)?;
    }
    if first as usize != shape.rows {
        return Err(corrupt("cluster sizes do not add up"));
    }
    Ok((clusters, codes_at))
}

/// Positions in the block of the rows a filter permits.
fn permitted(allow: &RoaringBitmap, entry: &ClusterEntry, block: &CodeBlock) -> Vec<u32> {
    let own = allow.range(entry.rows.clone()).map(|row| row - entry.rows.start);
    let guests = (entry.rows.len() as u32..).zip(block.guests()).filter(|(_, row)| allow.contains(*row));
    own.chain(guests.map(|(position, _)| position)).collect()
}

/// Tells whether a row belongs to one of the probed clusters.
struct ProbedRows(Vec<Range<u32>>);

impl ProbedRows {
    fn new(clusters: impl Iterator<Item = Range<u32>>) -> Self {
        let mut ranges: Vec<_> = clusters.collect();
        ranges.sort_unstable_by_key(|r| r.start);
        Self(ranges)
    }

    fn contains(&self, row: u32) -> bool {
        self.0.get(self.0.partition_point(|r| r.end <= row)).is_some_and(|r| r.contains(&row))
    }
}

/// One round trip. A reader that returns the wrong number of buffers is a bug,
/// and pairing them up anyway would silently drop rows.
async fn read(reader: &dyn BlobReader, key: &str, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
    let blocks = reader.read_ranges(key, ranges).await?;
    if blocks.len() != ranges.len() {
        return Err(corrupt("reader returned the wrong number of ranges"));
    }
    Ok(blocks)
}

/// Orders a max-heap so the best cluster comes out first, ties by number.
struct Promise {
    cluster: usize,
    dot: f32,
    score: f32,
}

impl Ord for Promise {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score.total_cmp(&other.score).then(other.cluster.cmp(&self.cluster))
    }
}
impl PartialOrd for Promise {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Promise {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Promise {}
