//! The single task that claims log positions for one writer.

use std::sync::Arc;
use std::time::Duration;

use coldseek_core::{
    Error, Result, WalOp,
    keys::Namespace,
    wal::{BatchId, WalEntry},
};
use futures::future::join_all;
use object_store::{ObjectStore, PutMode, PutPayload, path::Path};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout_at};

use super::{Request, WAL_RETENTION, WalConfig};
use crate::manifest_store::ManifestStore;
use crate::retry::{Retry, share};

const BACKOFF: Duration = Duration::from_millis(100);
/// Lost positions in a row before looking ahead for the end of the log. One lost
/// position is normal contention, several mean this writer is far behind.
const LOSSES_BEFORE_SEARCH: u32 = 2;
const MAX_LOOKAHEAD: u64 = 16;

pub(super) struct Committer {
    store: Arc<dyn ObjectStore>,
    ns: Namespace,
    manifests: ManifestStore,
    retry: Retry,
    writer: u128,
    next_batch: u64,
    /// The position to try next. Every position before it is known to have been
    /// written, so claiming it can't leave a gap.
    next_seq: u64,
}

enum Claim {
    Ours,
    Taken,
}

impl Committer {
    pub async fn open(store: Arc<dyn ObjectStore>, ns: Namespace, cfg: &WalConfig, writer: u128) -> Result<Self> {
        let seed = writer as u64;
        let manifests = ManifestStore::with_seed(store.clone(), ns.clone(), seed);
        let retry = Retry::new(cfg.max_attempts, cfg.put_timeout, BACKOFF, seed);
        let Some((manifest, _)) = manifests.load().await? else { return Err(missing(&ns)) };
        let mut committer = Self { store, ns, manifests, retry, writer, next_batch: 0, next_seq: 0 };
        committer.next_seq = committer.first_free(manifest.wal_indexed + 1).await?;
        Ok(committer)
    }

    pub async fn run(mut self, mut requests: mpsc::Receiver<Request>, cfg: WalConfig) {
        let mut held = None;
        while let Some(batch) = gather(&mut requests, &mut held, &cfg).await {
            let mut ops = Vec::with_capacity(batch.iter().map(|r| r.ops.len()).sum());
            let mut waiting: Vec<(oneshot::Sender<_>, _)> = Vec::with_capacity(batch.len());
            for request in batch {
                ops.extend(request.ops);
                waiting.push((request.reply, request._room));
            }
            let outcome = self.commit(ops).await.map_err(Arc::new);
            for (reply, _room) in waiting {
                // A caller that has gone away just doesn't hear the answer.
                let _ = reply.send(outcome.as_ref().map(|seq| *seq).map_err(share));
            }
        }
    }

    /// Returns only once the entry is stored where every reader will find it.
    async fn commit(&mut self, ops: Vec<WalOp>) -> Result<u64> {
        let id = BatchId { writer: self.writer, batch: self.next_batch };
        self.next_batch += 1;
        let mut entry = WalEntry { id, seq: self.next_seq, ops };
        loop {
            let first_put = self.place(&mut entry).await?;
            // The floor is published before anything below it is deleted. So if
            // our PUT succeeded because the old object was gone, a manifest read
            // after the PUT is certain to show it.
            let manifest = match self.manifests.load().await {
                Ok(Some((manifest, _))) => manifest,
                Ok(None) => return Err(missing(&self.ns)),
                Err(e) => return Err(uncertain(entry.seq, &format!("stored, but the floor is unknown: {e}"))),
            };
            if entry.seq >= manifest.wal_floor {
                return Ok(entry.seq);
            }
            self.next_seq = self.next_seq.max(manifest.wal_indexed + 1);
            if first_put.elapsed() >= WAL_RETENTION / 2 {
                return Err(uncertain(entry.seq, "stalled for so long that it may already be indexed"));
            }
            tracing::warn!(ns = self.ns.as_str(), seq = entry.seq, "landed on a deleted position, appending again");
        }
    }

    /// Stores the entry at the first position nobody else holds, and returns when
    /// the first PUT to that position was sent.
    async fn place(&mut self, entry: &mut WalEntry) -> Result<Instant> {
        let mut losses = 0;
        loop {
            entry.seq = self.next_seq;
            let started = Instant::now();
            let claim = self.claim(entry).await?;
            self.next_seq = entry.seq + 1;
            if matches!(claim, Claim::Ours) {
                return Ok(started);
            }
            losses += 1;
            if losses >= LOSSES_BEFORE_SEARCH {
                // If the search fails, the next position is still a safe guess.
                self.next_seq = self.first_free(self.next_seq).await.unwrap_or(self.next_seq);
            }
        }
    }

    /// Tries one position until it is known who holds it. Whatever error a PUT
    /// ends in, only the object itself says what happened: "already exists" may
    /// mean our own earlier attempt, or on S3 a 409 where nothing was written.
    async fn claim(&self, entry: &WalEntry) -> Result<Claim> {
        let key = Path::from(self.ns.wal(entry.seq));
        let payload = PutPayload::from(entry.encode()?);
        let mut last = String::new();
        for attempt in 0..self.retry.max_attempts {
            if attempt > 0 {
                self.retry.pause(attempt - 1).await;
            }
            let put = self.retry.put(self.store.as_ref(), &key, payload.clone(), PutMode::Create.into()).await;
            let Err(failure) = put else { return Ok(Claim::Ours) };
            last = failure.error.to_string();
            match self.retry.try_read(self.store.as_ref(), &key).await {
                Ok(Some(object)) if WalEntry::decode(&object.bytes)?.id == entry.id => return Ok(Claim::Ours),
                Ok(Some(_)) => return Ok(Claim::Taken),
                Ok(None) => {}
                Err(unread) => last = unread.error.to_string(),
            }
            if failure.permanent {
                break;
            }
        }
        Err(uncertain(entry.seq, &last))
    }

    /// The first position at or after `from` with no object. All positions
    /// before `from` must be known to have been written.
    async fn first_free(&self, mut from: u64) -> Result<u64> {
        let mut width = 2;
        loop {
            let keys: Vec<_> = (from..from + width).map(|seq| Path::from(self.ns.wal(seq))).collect();
            for exists in join_all(keys.iter().map(|key| self.retry.exists(self.store.as_ref(), key))).await {
                if !exists? {
                    return Ok(from);
                }
                from += 1;
            }
            width = (width * 2).min(MAX_LOOKAHEAD);
        }
    }
}

/// Waits for an append, then collects more until `linger` after the first was
/// queued. Time spent waiting behind the previous commit counts towards it.
async fn gather(
    requests: &mut mpsc::Receiver<Request>,
    held: &mut Option<Request>,
    cfg: &WalConfig,
) -> Option<Vec<Request>> {
    let first = match held.take() {
        Some(request) => request,
        None => requests.recv().await?,
    };
    let deadline = first.queued + cfg.linger;
    let (mut ops, mut bytes) = (first.ops.len(), first.bytes);
    let mut batch = vec![first];
    while ops < cfg.max_batch_ops && bytes < cfg.max_batch_bytes {
        let Ok(Some(request)) = timeout_at(deadline, requests.recv()).await else { break };
        if ops + request.ops.len() > cfg.max_batch_ops || bytes + request.bytes > cfg.max_batch_bytes {
            *held = Some(request);
            break;
        }
        ops += request.ops.len();
        bytes += request.bytes;
        batch.push(request);
    }
    Some(batch)
}

fn missing(ns: &Namespace) -> Error {
    Error::NotFound(format!("namespace {}", ns.as_str()))
}

fn uncertain(seq: u64, why: &str) -> Error {
    Error::Uncertain(format!("log position {seq}: {why}"))
}
