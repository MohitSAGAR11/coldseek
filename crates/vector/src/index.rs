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

#[derive(Debug, Clone)]
struct ClusterEntry {
    rows: Range<u32>,
    crc: u32,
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
        let clusters = read_clusters(&shape, &centroids, &hot.section(layout::TAG_CLUSTERS)?)?;
        let (codes, int8) = (hot.cold_range(layout::TAG_CODES)?, hot.cold_range(layout::TAG_INT8)?);
        let expected = (shape.code_block_start(shape.clusters, shape.rows), shape.record_start(shape.rows), file.len);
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

    /// The `probes` nearest clusters that hold at least one permitted row.
    fn choose_clusters(&self, query: &[f32], probes: usize, allow: Option<&RoaringBitmap>) -> Vec<Probe> {
        let query_norm = dot_f32(query, query);
        let scored = self.centroids.chunks_exact(self.shape.dim).zip(&self.clusters).enumerate();
        // A heap sorts only as far as needed, even when a filter skips many clusters.
        let mut nearest: BinaryHeap<Nearest> = scored
            .map(|(cluster, (centroid, entry))| {
                let dot = dot_f32(query, centroid);
                Nearest { cluster, dot, squared: query_norm + entry.norm - 2.0 * dot }
            })
            .collect();
        std::iter::from_fn(|| nearest.pop())
            .filter(|n| allow.is_none_or(|a| a.range_cardinality(self.clusters[n.cluster].rows.clone()) > 0))
            .take(probes.max(1))
            .map(|n| Probe { cluster: n.cluster, dot: n.dot, distance: n.squared.max(0.0).sqrt() })
            .collect()
    }

    /// Estimates every permitted row of the probed clusters. Returns the rows worth
    /// reranking, in file order, and how many were looked at.
    fn scan(
        &self,
        rotated: &[f32],
        params: &SearchParams,
        allow: Option<&RoaringBitmap>,
        probes: &[Probe],
        blocks: &[Bytes],
    ) -> Result<(Vec<u32>, u64)> {
        let code = QueryCode::new(rotated);
        // Ranked by the highest score each row could plausibly have.
        let mut hopeful = TopK::new(params.k.saturating_mul(params.rerank.max(1)));
        let mut lowest = TopK::new(params.k);
        let mut scanned = 0;
        for (probe, bytes) in probes.iter().zip(blocks) {
            let entry = &self.clusters[probe.cluster];
            let block = CodeBlock::parse(bytes, entry.crc, entry.rows.len(), self.shape.code_len())?;
            // Positions within the cluster. A filter usually leaves only a few.
            let start = entry.rows.start;
            let permitted: Option<Vec<u32>> =
                allow.map(|a| a.range(entry.rows.clone()).map(|row| row - start).collect());
            let projections = code.project(&block.codes(permitted.as_deref()));
            for (i, projection) in projections.iter().enumerate() {
                let position = permitted.as_ref().map_or(i as u32, |p| p[i]);
                let factors = block.factors(position as usize);
                let estimate = factors.estimate(probe.dot, *projection);
                let error = factors.error * probe.distance;
                hopeful.push(ScoredRow { row: start + position, score: estimate + error });
                lowest.push(ScoredRow { row: start + position, score: estimate - error });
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
        let rows = &self.clusters[cluster].rows;
        let start = self.codes_at + self.shape.code_block_start(cluster, rows.start as usize);
        start..start + self.shape.code_block_len(rows.len())
    }

    fn record_range(&self, row: u32) -> Range<u64> {
        let start = |row| self.int8_at + self.shape.record_start(row);
        start(row as usize)..start(row as usize + 1)
    }
}

fn read_clusters(shape: &Shape, centroids: &[f32], table: &[u8]) -> Result<Vec<ClusterEntry>> {
    if centroids.len() != shape.clusters * shape.dim || table.len() != shape.clusters * 8 {
        return Err(corrupt("cluster table has the wrong size"));
    }
    let (entries, _) = table.as_chunks::<8>();
    let mut clusters = Vec::with_capacity(shape.clusters);
    let mut first = 0u32;
    for (entry, centroid) in entries.iter().zip(centroids.chunks_exact(shape.dim.max(1))) {
        let [rows, crc] = layout::u32s(entry)[..] else { return Err(corrupt("cluster table")) };
        let end = first.checked_add(rows).ok_or_else(|| corrupt("cluster sizes overflow"))?;
        clusters.push(ClusterEntry { rows: first..end, crc, norm: dot_f32(centroid, centroid) });
        first = end;
    }
    if first as usize != shape.rows {
        return Err(corrupt("cluster sizes do not add up"));
    }
    Ok(clusters)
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

/// Orders a max-heap so the closest centroid comes out first, ties by number.
struct Nearest {
    cluster: usize,
    dot: f32,
    squared: f32,
}

impl Ord for Nearest {
    fn cmp(&self, other: &Self) -> Ordering {
        other.squared.total_cmp(&self.squared).then(other.cluster.cmp(&self.cluster))
    }
}
impl PartialOrd for Nearest {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Nearest {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Nearest {}
