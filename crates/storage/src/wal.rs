//! Group-committed write-ahead log on conditional PUTs.

mod commit;
mod reader;

use std::{sync::Arc, time::Duration};

use coldseek_core::{
    Error, Result, WalOp,
    keys::Namespace,
    wal::{BatchId, WalEntry},
};
use object_store::ObjectStore;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use commit::Committer;
pub use reader::WalReader;

/// How long an entry can be expected to stay readable after it was written.
///
/// A writer that finds its entry below the floor has to append it again, in case
/// it landed on a deleted position. If the entry had in fact been indexed, that
/// second copy could undo a newer write to the same document. So whoever indexes
/// the log must do one of two things: keep entries for at least this long, or
/// skip repeats by `BatchId`. The engine skips repeats, which needs no clock.
///
/// The writer itself stops guessing after half this time and reports
/// `Error::Uncertain`, which also covers a manifest that has forgotten it.
pub const WAL_RETENTION: Duration = Duration::from_secs(600);

const QUEUED_APPENDS: usize = 256;
/// Appends waiting in memory may hold this many full batches. Beyond that
/// callers wait, so that a fast producer can't exhaust a small server.
const QUEUED_BATCHES: usize = 4;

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

/// One caller's append, on its way to the commit loop.
struct Request {
    ops: Vec<WalOp>,
    bytes: usize,
    queued: Instant,
    reply: oneshot::Sender<Result<u64>>,
    /// Held until the batch is finished.
    _room: OwnedSemaphorePermit,
}

/// Cheap to clone; clones share one commit loop.
#[derive(Clone)]
pub struct WalWriter {
    shared: Arc<Shared>,
}

struct Shared {
    queue: mpsc::Sender<Request>,
    room: Arc<Semaphore>,
    max_bytes: usize,
    task: AbortHandle,
}

/// `append` borrows the writer, so once the last clone is gone nobody is waiting
/// for a reply and the loop can stop wherever it is.
impl Drop for Shared {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl WalWriter {
    /// Starts at the first free position after the manifest's indexed prefix.
    pub async fn open(store: Arc<dyn ObjectStore>, ns: Namespace, cfg: WalConfig) -> Result<Self> {
        Self::open_as(store, ns, cfg, rand::random()).await
    }

    /// Like `open` with a chosen identity, so that a simulated run replays
    /// exactly. Two writers must never share an identity.
    pub async fn open_as(store: Arc<dyn ObjectStore>, ns: Namespace, cfg: WalConfig, writer: u128) -> Result<Self> {
        let committer = Committer::open(store, ns, &cfg, writer).await?;
        let (queue, requests) = mpsc::channel(QUEUED_APPENDS);
        let max_bytes = cfg.max_batch_bytes.min(u32::MAX as usize);
        let room = Arc::new(Semaphore::new(max_bytes.saturating_mul(QUEUED_BATCHES).min(Semaphore::MAX_PERMITS)));
        let task = tokio::spawn(committer.run(requests, cfg)).abort_handle();
        Ok(Self { shared: Arc::new(Shared { queue, room, max_bytes, task }) })
    }

    /// Resolves only once the batch is durable. Returns its sequence number.
    ///
    /// After `Error::Uncertain`, or if this future is dropped, the ops may or may
    /// not become durable.
    pub async fn append(&self, ops: Vec<WalOp>) -> Result<u64> {
        if ops.is_empty() {
            return Err(Error::invalid("nothing to append"));
        }
        let (ops, bytes) = measure(ops)?;
        if bytes > self.shared.max_bytes {
            return Err(Error::invalid(format!("append of {bytes} bytes is over the {} limit", self.shared.max_bytes)));
        }
        let stopped = || Error::storage(std::io::Error::other("the commit loop has stopped, nothing was written"));
        let permits = u32::try_from(bytes).unwrap_or(u32::MAX);
        let room = self.shared.room.clone().acquire_many_owned(permits).await.map_err(|_| stopped())?;
        let (reply, answer) = oneshot::channel();
        let request = Request { ops, bytes, queued: Instant::now(), reply, _room: room };
        self.shared.queue.send(request).await.map_err(|_| stopped())?;
        answer.await.unwrap_or_else(|_| Err(Error::Uncertain("the commit loop stopped before replying".into())))
    }
}

/// Encodes the ops as an entry of their own. That gives the exact size, and an op
/// that can't be encoded fails its own append instead of a whole shared batch.
fn measure(ops: Vec<WalOp>) -> Result<(Vec<WalOp>, usize)> {
    let entry = WalEntry { id: BatchId { writer: 0, batch: 0 }, seq: 0, ops };
    let bytes = entry.encode()?.len();
    Ok((entry.ops, bytes))
}
