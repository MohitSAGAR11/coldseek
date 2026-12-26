//! The manifest is the single mutable object per namespace. Replacing it with a
//! conditional write is what makes a new index visible, all at once.

use serde::{Deserialize, Serialize};

/// Where a segment file lives, and how much of it to load on open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
    pub key: String,
    pub len: u64,
    pub hot_len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub id: String,
    pub rows: u32,
    pub vectors: FileRef,
    pub text: FileRef,
    pub filters: FileRef,
    pub docs: FileRef,
    /// Full-precision vectors, read only when segments are merged. Absent for
    /// segments too large to ever be merged on the server.
    pub raw: Option<FileRef>,
    /// Rows replaced or deleted since the segment was built.
    pub tombstones: Option<FileRef>,
}

/// An object no longer referenced, kept until old readers are surely gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retired {
    pub key: String,
    pub retired_at_ms: u64,
}

/// How far one writer's batches have been indexed.
///
/// A writer that stalls can append a batch a second time after the first copy
/// was indexed. Applying it again would undo newer writes to the same documents,
/// so batches at or below `batch` are skipped wherever they turn up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterProgress {
    /// Hex, because JSON numbers can't hold 128 bits.
    pub writer: String,
    pub batch: u64,
    /// Where that batch was indexed from. The oldest writers are forgotten first.
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    /// Increases by one on every swap.
    pub epoch: u64,
    pub dim: u32,
    pub segments: Vec<SegmentMeta>,
    /// WAL entries `1..=wal_indexed` are fully contained in `segments`.
    pub wal_indexed: u64,
    /// WAL entries below this may already be deleted. Published BEFORE anything
    /// is deleted. A writer whose entry lands below it must not acknowledge.
    pub wal_floor: u64,
    #[serde(default)]
    pub writers: Vec<WriterProgress>,
    #[serde(default)]
    pub retired: Vec<Retired>,
}

impl Manifest {
    pub const FORMAT: u32 = 1;
    /// The manifest is read on every query, so the list has to stay short.
    pub const MAX_WRITERS: usize = 128;

    pub fn empty(dim: u32) -> Self {
        Self {
            format: Self::FORMAT,
            epoch: 1,
            dim,
            segments: vec![],
            wal_indexed: 0,
            wal_floor: 1,
            writers: vec![],
            retired: vec![],
        }
    }
    pub fn rows(&self) -> u64 {
        self.segments.iter().map(|s| u64::from(s.rows)).sum()
    }
}
