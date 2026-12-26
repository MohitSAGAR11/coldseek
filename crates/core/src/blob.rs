//! Read access to immutable objects, as the index crates see it.
//!
//! The vector and text crates never touch the object store directly. They ask a
//! `BlobReader`, which in production is cached and traced per query.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Mutex;

use async_trait::async_trait;
use bytes::Bytes;

use crate::{Error, Result};

#[async_trait]
pub trait BlobReader: Send + Sync {
    /// Reads several ranges of one object. One call is one round trip: ranges
    /// are fetched concurrently, and results come back in the order asked for.
    /// A range past the end of the object is an error, never a short read.
    async fn read_ranges(&self, key: &str, ranges: &[Range<u64>]) -> Result<Vec<Bytes>>;

    async fn read_range(&self, key: &str, range: Range<u64>) -> Result<Bytes> {
        let mut out = self.read_ranges(key, std::slice::from_ref(&range)).await?;
        out.pop().ok_or_else(|| Error::corrupt("reader returned no data"))
    }
}

/// In-memory reader for tests. Counts round trips so tests can assert on them.
#[derive(Default)]
pub struct MemBlobs {
    blobs: Mutex<HashMap<String, Bytes>>,
    calls: Mutex<Vec<(String, u64)>>,
}

impl MemBlobs {
    pub fn insert(&self, key: &str, bytes: Bytes) {
        self.blobs.lock().unwrap().insert(key.into(), bytes);
    }
    /// One `(key, total bytes)` entry per `read_ranges` call so far.
    pub fn calls(&self) -> Vec<(String, u64)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl BlobReader for MemBlobs {
    async fn read_ranges(&self, key: &str, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        let blob = self.blobs.lock().unwrap().get(key).cloned().ok_or_else(|| Error::NotFound(key.into()))?;
        let total = ranges.iter().map(|r| r.end.saturating_sub(r.start)).sum();
        self.calls.lock().unwrap().push((key.into(), total));
        ranges
            .iter()
            .map(|r| {
                if r.start > r.end || r.end > blob.len() as u64 {
                    return Err(Error::corrupt(format!("range {r:?} outside {key}")));
                }
                Ok(blob.slice(r.start as usize..r.end as usize))
            })
            .collect()
    }
}
