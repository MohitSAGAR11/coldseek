//! A consistent view of one namespace: the segments a manifest names, plus every
//! WAL entry after them.
//!
//! A document is live in exactly one place. `dead` hides a segment's copy as
//! soon as a later WAL entry replaces or deletes it.

use std::{collections::HashMap, sync::Arc};

use coldseek_core::{
    BlobReader, BuiltFile, ContainerWriter, Document, Error, FileRef, HotRegion, Manifest, Result, SegmentMeta, WalOp,
    container::kind, manifest::WriterProgress, wal::WalEntry,
};
use coldseek_storage::ManifestVersion;
use roaring::RoaringBitmap;
use tokio::sync::OnceCell;

use crate::{Env, segment::OpenSegment, tail_text::TailText};

const ROWS: u32 = 1;

pub struct LiveSegment {
    pub meta: SegmentMeta,
    pub open: Arc<OpenSegment>,
    /// Rows recorded as dead in the manifest's tombstone file.
    pub tombstones: Arc<RoaringBitmap>,
    /// `tombstones` plus rows replaced by the WAL tail.
    pub dead: RoaringBitmap,
}

pub struct Snapshot {
    pub manifest: Manifest,
    pub version: ManifestVersion,
    pub segments: Vec<LiveSegment>,
    pub entries: Vec<Arc<WalEntry>>,
    /// Surviving upserts in the tail, as positions into `entries`.
    live: Vec<(usize, usize)>,
    tail_text: OnceCell<TailText>,
    /// Progress of every writer once this tail is indexed.
    pub writers: Vec<WriterProgress>,
}

impl Snapshot {
    /// Reuses whatever `prev` already has open, so a refresh after a small change
    /// loads only what is new.
    pub async fn assemble(
        reader: &dyn BlobReader,
        manifest: Manifest,
        version: ManifestVersion,
        entries: Vec<Arc<WalEntry>>,
        prev: Option<&Self>,
    ) -> Result<Self> {
        let (writers, latest) = replay(&manifest.writers, &entries);
        let opened = futures::future::try_join_all(manifest.segments.iter().map(|meta| open_one(reader, meta, prev)));
        let segments = opened
            .await?
            .into_iter()
            .zip(&manifest.segments)
            .map(|((open, tombstones), meta)| {
                let replaced: RoaringBitmap = latest.keys().filter_map(|id| open.docs.row_of(id)).collect();
                let dead = &*tombstones | replaced;
                LiveSegment { meta: meta.clone(), open, tombstones, dead }
            })
            .collect();
        let mut live: Vec<_> =
            latest.into_values().filter(|&(e, o)| matches!(entries[e].ops[o], WalOp::Upsert(_))).collect();
        live.sort_unstable();
        Ok(Self { manifest, version, segments, entries, live, tail_text: OnceCell::new(), writers })
    }

    pub fn last_seq(&self) -> u64 {
        self.entries.last().map_or(self.manifest.wal_indexed, |e| e.seq)
    }

    /// Unindexed documents. A document's position here identifies it.
    pub fn tail_docs(&self) -> impl ExactSizeIterator<Item = &Document> {
        (0..self.live.len()).map(|i| self.tail_doc(i))
    }

    pub fn tail_doc(&self, position: usize) -> &Document {
        let (e, o) = self.live[position];
        match &self.entries[e].ops[o] {
            WalOp::Upsert(d) => d,
            WalOp::Delete(_) => unreachable!("`live` holds upserts only"),
        }
    }

    /// `None` when there is nothing unindexed. Rows are positions in the tail.
    ///
    /// Built in its own task, so that a caller who gives up doesn't waste the work.
    pub async fn tail_text(self: &Arc<Self>, env: &Env) -> Result<Option<&TailText>> {
        if self.live.is_empty() {
            return Ok(None);
        }
        if !self.tail_text.initialized() {
            let (snap, env) = (self.clone(), env.clone());
            let build = async move {
                let docs = snap.clone();
                snap.tail_text.get_or_try_init(|| TailText::build(docs, &env)).await.map(|_| ())
            };
            tokio::spawn(build).await.map_err(Error::storage)??;
        }
        Ok(self.tail_text.get())
    }

    pub fn documents(&self) -> u64 {
        let indexed: u64 = self.segments.iter().map(|s| u64::from(s.meta.rows) - s.dead.len()).sum();
        indexed + self.live.len() as u64
    }

    pub fn memory_bytes(&self) -> usize {
        self.segments.iter().map(|s| s.open.memory_bytes()).sum()
    }
}

type LatestOps<'a> = HashMap<&'a str, (usize, usize)>;

/// Applies the tail in order. The last operation on each id wins, and a batch
/// that was already applied is skipped. A writer's batches are numbered upwards
/// and stored in that order, so remembering the highest one is enough.
fn replay<'a>(indexed: &[WriterProgress], entries: &'a [Arc<WalEntry>]) -> (Vec<WriterProgress>, LatestOps<'a>) {
    let mut progress: HashMap<String, WriterProgress> = indexed.iter().map(|w| (w.writer.clone(), w.clone())).collect();
    let mut latest = HashMap::new();
    for (e, entry) in entries.iter().enumerate() {
        let writer = format!("{:032x}", entry.id.writer);
        if progress.get(&writer).is_some_and(|w| w.batch >= entry.id.batch) {
            continue;
        }
        progress.insert(writer.clone(), WriterProgress { writer, batch: entry.id.batch, seq: entry.seq });
        for (o, op) in entry.ops.iter().enumerate() {
            latest.insert(op.id(), (e, o));
        }
    }
    let mut writers: Vec<_> = progress.into_values().collect();
    writers.sort_unstable_by_key(|w| std::cmp::Reverse(w.seq));
    writers.truncate(Manifest::MAX_WRITERS);
    (writers, latest)
}

async fn open_one(
    reader: &dyn BlobReader,
    meta: &SegmentMeta,
    prev: Option<&Snapshot>,
) -> Result<(Arc<OpenSegment>, Arc<RoaringBitmap>)> {
    let known = prev.and_then(|p| p.segments.iter().find(|s| s.meta.id == meta.id));
    let open = async {
        match known {
            Some(s) => Ok(s.open.clone()),
            None => OpenSegment::open(reader, meta).await.map(Arc::new),
        }
    };
    let tombstones = async {
        match (known, &meta.tombstones) {
            (Some(s), t) if s.meta.tombstones == *t => Ok(s.tombstones.clone()),
            (_, None) => Ok(Arc::default()),
            (_, Some(file)) => read_tombstones(reader, file).await.map(Arc::new),
        }
    };
    futures::try_join!(open, tombstones)
}

pub fn build_tombstones(rows: &RoaringBitmap) -> Result<BuiltFile> {
    let mut bytes = Vec::with_capacity(rows.serialized_size());
    rows.serialize_into(&mut bytes).map_err(Error::storage)?;
    Ok(ContainerWriter::new(kind::TOMBSTONES).hot(ROWS, bytes).finish())
}

async fn read_tombstones(reader: &dyn BlobReader, file: &FileRef) -> Result<RoaringBitmap> {
    let hot = HotRegion::parse(kind::TOMBSTONES, reader.read_range(&file.key, 0..file.hot_len).await?)?;
    RoaringBitmap::deserialize_from(&hot.section(ROWS)?[..]).map_err(|e| Error::corrupt(format!("tombstones: {e}")))
}
