//! Per-namespace state: the current snapshot and how it is kept fresh.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};

use coldseek_core::{Document, Error, Manifest, Result, WalOp, keys::Namespace, wal::WalEntry};
use coldseek_storage::{BlockCache, ManifestStore, WalReader, WalWriter};
use object_store::ObjectStore;
use tokio::sync::{Mutex, OnceCell};

use crate::{EngineConfig, Env, snapshot::Snapshot};

const RELOADS: u32 = 5;

/// Turns a missing segment file into a conflict. The manifest named it, so another
/// server has replaced it since. "Not found" would be an answer about the
/// document or namespace the caller asked for, and a wrong one.
pub fn replaced(e: Error) -> Error {
    match e {
        Error::NotFound(key) => Error::Conflict(format!("{key} was replaced while it was being read")),
        e => e,
    }
}

struct Refreshed {
    started: u64,
    snapshot: Arc<Snapshot>,
}

pub struct NamespaceState {
    pub ns: Namespace,
    pub store: Arc<dyn ObjectStore>,
    pub cfg: EngineConfig,
    pub cache: BlockCache,
    pub env: Env,
    pub manifests: ManifestStore,
    wal: WalReader,
    writer: OnceCell<WalWriter>,
    /// Orders events without a clock, since two clock readings can be equal.
    ticket: AtomicU64,
    refreshing: Mutex<Option<Refreshed>>,
    current: RwLock<Option<Arc<Snapshot>>>,
    pub compacting: Mutex<()>,
}

impl NamespaceState {
    pub fn new(ns: Namespace, store: Arc<dyn ObjectStore>, cache: BlockCache, cfg: EngineConfig, env: Env) -> Self {
        Self {
            manifests: ManifestStore::with_seed(store.clone(), ns.clone(), env.random_seed()),
            wal: WalReader::with_seed(store.clone(), ns.clone(), env.random_seed()),
            writer: OnceCell::new(),
            ticket: AtomicU64::new(0),
            refreshing: Mutex::new(None),
            current: RwLock::new(None),
            compacting: Mutex::new(()),
            ns,
            store,
            cfg,
            cache,
            env,
        }
    }

    pub fn ticket(&self) -> u64 {
        self.ticket.fetch_add(1, Ordering::SeqCst)
    }

    /// The last loaded view, possibly stale.
    pub fn cached(&self) -> Option<Arc<Snapshot>> {
        self.current.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A view containing every write acknowledged before `arrived` was issued.
    ///
    /// Concurrent callers share one refresh, but only one that STARTED after they
    /// arrived. One already running may have read the log before their write.
    pub async fn refresh(&self, arrived: u64) -> Result<Arc<Snapshot>> {
        let mut last = self.refreshing.lock().await;
        if let Some(r) = last.as_ref().filter(|r| r.started > arrived) {
            return Ok(r.snapshot.clone());
        }
        let started = self.ticket();
        let snapshot = self.load(self.cached()).await?;
        *last = Some(Refreshed { started, snapshot: snapshot.clone() });
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Some(snapshot.clone());
        Ok(snapshot)
    }

    async fn load(&self, mut prev: Option<Arc<Snapshot>>) -> Result<Arc<Snapshot>> {
        let mut last_error = Error::Conflict("namespace kept changing while loading".into());
        for _ in 0..RELOADS {
            match self.try_load(prev.as_ref()).await {
                Ok(s) => return Ok(s),
                // The log was trimmed, or a merged segment deleted, under us. The
                // current manifest no longer depends on what went missing.
                Err(e @ Error::Conflict(_)) => {
                    last_error = e;
                    prev = None;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_error)
    }

    async fn try_load(&self, prev: Option<&Arc<Snapshot>>) -> Result<Arc<Snapshot>> {
        // Reading the log from where we left off, alongside the manifest, keeps
        // the common "nothing changed" check to one step.
        let ahead = async {
            match prev {
                Some(p) => self.wal.tail(p.last_seq()).await.map(Some),
                None => Ok(None),
            }
        };
        let (found, ahead) = futures::try_join!(self.manifests.load(), ahead)?;
        let (manifest, version) = found.ok_or_else(|| Error::NotFound(format!("namespace {}", self.ns.as_str())))?;
        if manifest.format != Manifest::FORMAT {
            return Err(Error::corrupt(format!("unsupported manifest format {}", manifest.format)));
        }

        let entries = match (prev, ahead) {
            (Some(p), Some(new)) if p.last_seq() + new.len() as u64 >= manifest.wal_indexed => {
                if new.is_empty() && p.manifest.epoch == manifest.epoch {
                    return Ok(p.clone());
                }
                let all = p.entries.iter().cloned().chain(new.into_iter().map(Arc::new));
                all.filter(|e| e.seq > manifest.wal_indexed).collect()
            }
            _ => self.wal.tail(manifest.wal_indexed).await?.into_iter().map(Arc::new).collect::<Vec<Arc<WalEntry>>>(),
        };
        // Hot regions live inside the open segment, so they skip the block cache.
        let reader = self.cache.reader(true);
        let next =
            Snapshot::assemble(&reader, manifest, version, entries, prev.map(Arc::as_ref)).await.map_err(replaced)?;
        Ok(Arc::new(next))
    }

    /// Creates the namespace on first write.
    async fn writer(&self) -> Result<&WalWriter> {
        let open = || async {
            if self.manifests.load().await?.is_none() {
                match self.manifests.create(&Manifest::empty(self.cfg.dim as u32)).await {
                    Ok(_) | Err(Error::Conflict(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            let id = self.env.random_id();
            WalWriter::open_as(self.store.clone(), self.ns.clone(), self.cfg.wal.clone(), id).await
        };
        self.writer.get_or_try_init(open).await
    }

    pub async fn append(&self, ops: Vec<WalOp>) -> Result<u64> {
        self.writer().await?.append(ops).await
    }

    pub async fn upsert(&self, docs: Vec<Document>) -> Result<u64> {
        let ops = docs.into_iter().map(|d| d.validated(self.cfg.dim).map(WalOp::Upsert)).collect::<Result<Vec<_>>>()?;
        self.append(ops).await
    }
}
