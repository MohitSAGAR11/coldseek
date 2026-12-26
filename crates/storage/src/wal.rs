//! Group-committed write-ahead log on conditional PUTs.

use std::{sync::Arc, time::Duration};

use coldseek_core::{Result, WalOp, keys::Namespace, wal::WalEntry};
use object_store::ObjectStore;

#[derive(Debug, Clone)]
pub struct WalConfig {
    /// How long to gather writes before committing them as one object.
    pub linger: Duration,
    pub max_batch_ops: usize,
    pub max_batch_bytes: usize,
    pub put_timeout: Duration,
    /// Give up with `Error::Uncertain` after this many attempts.
    pub max_attempts: u32,
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            linger: Duration::from_millis(200),
            max_batch_ops: 1_000,
            max_batch_bytes: 8 << 20,
            put_timeout: Duration::from_secs(10),
            max_attempts: 8,
        }
    }
}

/// Cheap to clone; clones share one commit loop.
#[derive(Clone)]
pub struct WalWriter {}

impl WalWriter {
    /// Starts at the first free position after the manifest's indexed prefix.
    pub async fn open(_store: Arc<dyn ObjectStore>, _ns: Namespace, _cfg: WalConfig) -> Result<Self> {
        todo!("worker 1")
    }
    /// Resolves only once the batch is durable. Returns its sequence number.
    pub async fn append(&self, _ops: Vec<WalOp>) -> Result<u64> {
        todo!("worker 1")
    }
}

pub struct WalReader {}

impl WalReader {
    pub fn new(_store: Arc<dyn ObjectStore>, _ns: Namespace) -> Self {
        todo!("worker 1")
    }
    /// Every entry after `after`, in order, found by reading forward until a key
    /// is missing. Uses GETs, not LISTs, which cost ten times more on R2.
    pub async fn tail(&self, _after: u64) -> Result<Vec<WalEntry>> {
        todo!("worker 1")
    }
}
