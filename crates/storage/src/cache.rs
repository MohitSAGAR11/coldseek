//! Byte-bounded block cache, and a per-query reader that records a trace.

use std::{ops::Range, sync::Arc};

use async_trait::async_trait;
use bytes::Bytes;
use coldseek_core::{BlobReader, Result, service::StorageRead};
use object_store::ObjectStore;

/// Shared by all queries. Segment files are immutable, so entries never go stale.
#[derive(Clone)]
pub struct BlockCache {}

impl BlockCache {
    pub fn new(_store: Arc<dyn ObjectStore>, _max_bytes: u64) -> Self {
        todo!("worker 1")
    }
    /// A reader for one query. With `fresh`, it neither reads nor fills the cache.
    pub fn reader(&self, _fresh: bool) -> TracedReader {
        todo!("worker 1")
    }
    pub fn clear(&self) {
        todo!("worker 1")
    }
    pub fn bytes_used(&self) -> u64 {
        todo!("worker 1")
    }
}

/// Clones share one trace. `stage` labels reads and groups them into trips.
#[derive(Clone)]
pub struct TracedReader {}

impl TracedReader {
    /// Reads through the returned reader are recorded under this label and trip.
    #[must_use]
    pub fn stage(&self, _trip: u32, _label: &str) -> Self {
        todo!("worker 1")
    }
    pub fn reads(&self) -> Vec<StorageRead> {
        todo!("worker 1")
    }
}

#[async_trait]
impl BlobReader for TracedReader {
    async fn read_ranges(&self, _key: &str, _ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        todo!("worker 1")
    }
}
