//! Per-namespace state: the current snapshot and how it is kept fresh.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};

use coldseek_core::{Document, Error, Manifest, Result, WalOp, keys::Namespace, wal::WalEntry};
use coldseek_storage::{BlockCache, ManifestStore, ManifestVersion, TracedReader, WalReader, WalWriter};
use object_store::ObjectStore;
use tokio::sync::{Mutex, OnceCell};

use crate::{EngineConfig, Env, snapshot::Snapshot};

const RELOADS: u32 = 5;

struct Refreshed {
    started: u64,
    latest: Latest,
}

/// A current view, and how many dependent storage steps it took to get it.
#[derive(Clone)]
pub struct Latest {
    pub snapshot: Arc<Snapshot>,
    pub steps: u32,
}

/// What the manifest and the log say now.
enum Check {
    Unchanged(Latest),
    Changed(Box<Checked>),
}

struct Checked {
    manifest: Manifest,
    version: ManifestVersion,
    entries: Vec<Arc<WalEntry>>,
    steps: u32,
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
    /// Documents this server wrote since it last compacted.
    pub unindexed: AtomicU64,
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
            unindexed: AtomicU64::new(0),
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

    /// Whether this namespace was ever seen in storage.
    pub fn exists(&self) -> bool {
        self.cached().is_some() || self.writer.initialized()
    }

    /// The current view, for callers that don't report a trace.
    pub async fn latest(self: &Arc<Self>) -> Result<Arc<Snapshot>> {
        Ok(self.refresh(self.ticket(), &self.cache.reader(true)).await?.snapshot)
    }

    /// A view containing every write acknowledged before `arrived` was issued.
    ///
    /// Concurrent callers share one refresh, but only one that STARTED after they
    /// arrived. One already running may have read the log before their write.
    ///
    /// Records its reads through `trace`, as `freshness` in trip 1 and `open` in
    /// trip 2.
    ///
    /// Runs in its own task, so what was loaded is kept even if the caller gives
    /// up. Otherwise opening a large namespace over slow storage could start
    /// again for every caller and never finish.
    pub async fn refresh(self: &Arc<Self>, arrived: u64, trace: &TracedReader) -> Result<Latest> {
        let (state, trace) = (self.clone(), trace.clone());
        tokio::spawn(async move { state.refresh_here(arrived, &trace).await }).await.map_err(Error::storage)?
    }

    async fn refresh_here(&self, arrived: u64, trace: &TracedReader) -> Result<Latest> {
        let since = trace.elapsed();
        let mut last = self.refreshing.lock().await;
        if let Some(r) = last.as_ref().filter(|r| r.started > arrived) {
            trace.stage(1, "freshness").record(&self.ns.manifest(), 0, since);
            return Ok(r.latest.clone());
        }
        let started = self.ticket();
        let latest = self.load(self.cached(), trace).await?;
        *last = Some(Refreshed { started, latest: latest.clone() });
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = Some(latest.snapshot.clone());
        Ok(latest)
    }

    async fn load(&self, prev: Option<Arc<Snapshot>>, trace: &TracedReader) -> Result<Latest> {
        let mut last_error = Error::Conflict("namespace kept changing while loading".into());
        let mut continue_log = true;
        for _ in 0..RELOADS {
            match self.try_load(prev.as_ref(), continue_log, trace).await {
                Ok(s) => return Ok(s),
                // The log was trimmed, or a merged segment deleted, under us. The
                // current manifest no longer depends on what went missing. Only our
                // place in the log is lost: segments that are open stay valid.
                Err(e @ Error::Conflict(_)) => {
                    last_error = e;
                    continue_log = false;
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_error)
    }

    async fn try_load(&self, prev: Option<&Arc<Snapshot>>, continue_log: bool, trace: &TracedReader) -> Result<Latest> {
        let (since, before) = (trace.elapsed(), self.wal.requests());
        let checked = self.check(prev.filter(|_| continue_log)).await;
        // Refreshes take turns, so every request since `before` is this one's.
        let requests = (self.wal.requests() - before) as u32;
        trace.stage(1, "freshness").record(&self.ns.manifest(), requests, since);
        let Checked { manifest, version, entries, steps } = match checked? {
            Check::Unchanged(latest) => return Ok(latest),
            Check::Changed(changed) => *changed,
        };
        // Hot regions live inside the open segment, so they skip the block cache.
        let open = trace.uncached().stage(2, "open");
        let epoch = manifest.epoch;
        let next = match Snapshot::assemble(&open, manifest, version, entries, prev.map(Arc::as_ref)).await {
            Ok(next) => next,
            Err(e) => return Err(self.explain_missing(e, epoch).await),
        };
        let opened = open.reads().iter().any(|r| r.stage == "open");
        Ok(Latest { snapshot: Arc::new(next), steps: steps + u32::from(opened) })
    }

    /// A segment file that the manifest of `epoch` named was not there. Usually
    /// another server has replaced it since, which is a conflict. If the manifest
    /// is still the same, the file is lost and trying again is no use.
    ///
    /// Never "not found": that would be an answer about the document or namespace
    /// the caller asked for, and a wrong one.
    pub async fn explain_missing(&self, e: Error, epoch: u64) -> Error {
        let Error::NotFound(key) = e else { return e };
        match self.manifests.load().await {
            Ok(Some((now, _))) if now.epoch == epoch => {
                Error::corrupt(format!("{key} is missing, but the manifest names it"))
            }
            Ok(_) => Error::Conflict(format!("{key} was replaced while it was being read")),
            Err(e) => e,
        }
    }

    async fn check(&self, prev: Option<&Arc<Snapshot>>) -> Result<Check> {
        // Reading the log from where we left off, alongside the manifest, keeps
        // the common "nothing changed" check to one step.
        let ahead = async {
            match prev {
                Some(p) => self.wal.tail(p.last_seq()).await.map(Some),
                None => Ok(None),
            }
        };
        let (found, ahead) = futures::try_join!(self.wal.manifests().load(), ahead)?;
        let (manifest, version) = found.ok_or_else(|| Error::NotFound(format!("namespace {}", self.ns.as_str())))?;
        if manifest.format != Manifest::FORMAT {
            return Err(Error::corrupt(format!("unsupported manifest format {}", manifest.format)));
        }

        // Without a previous view, the manifest had to come before the log.
        let mut steps = ahead.as_ref().map_or(1, |new| WalReader::steps(new.len()));
        let entries = match (prev, ahead) {
            (Some(p), Some(new)) if p.last_seq() + new.len() as u64 >= manifest.wal_indexed => {
                if new.is_empty() && p.manifest.epoch == manifest.epoch {
                    return Ok(Check::Unchanged(Latest { snapshot: p.clone(), steps }));
                }
                let all = p.entries.iter().cloned().chain(new.into_iter().map(Arc::new));
                all.filter(|e| e.seq > manifest.wal_indexed).collect()
            }
            _ => {
                let tail = self.wal.tail(manifest.wal_indexed).await?;
                steps += WalReader::steps(tail.len());
                tail.into_iter().map(Arc::new).collect()
            }
        };
        Ok(Check::Changed(Box::new(Checked { manifest, version, entries, steps })))
    }

    /// Creates the namespace on first write.
    async fn writer(&self) -> Result<&WalWriter> {
        let open = || async {
            let (ours, theirs) = (self.cfg.dim as u32, self.create_if_missing().await?);
            // The log accepts anything. Vectors of another length would be
            // acknowledged, and then break every search and every compaction.
            if ours != theirs {
                let message = format!("this namespace has {theirs} dims, but the server is set to {ours}");
                return Err(Error::invalid(message));
            }
            let id = self.env.random_id();
            WalWriter::open_as(self.store.clone(), self.ns.clone(), self.cfg.wal.clone(), id).await
        };
        self.writer.get_or_try_init(open).await
    }

    /// Returns the number of dimensions, which never changes.
    async fn create_if_missing(&self) -> Result<u32> {
        if let Some((manifest, _)) = self.manifests.load().await? {
            return Ok(manifest.dim);
        }
        let empty = Manifest::empty(self.cfg.dim as u32);
        match self.manifests.create(&empty).await {
            Ok(_) => Ok(empty.dim),
            Err(Error::Conflict(_)) => {
                let created = self.manifests.load().await?;
                created.map(|(m, _)| m.dim).ok_or_else(|| Error::NotFound(format!("namespace {}", self.ns.as_str())))
            }
            Err(e) => Err(e),
        }
    }

    pub async fn append(&self, ops: Vec<WalOp>) -> Result<u64> {
        self.writer().await?.append(ops).await
    }

    pub async fn upsert(&self, docs: Vec<Document>) -> Result<u64> {
        let ops = docs.into_iter().map(|d| d.validated(self.cfg.dim).map(WalOp::Upsert)).collect::<Result<Vec<_>>>()?;
        let documents = ops.len() as u64;
        let seq = self.append(ops).await?;
        // Not before: a compaction subtracts what it saw here, and may only
        // subtract documents that are sure to be in the log it reads next.
        self.unindexed.fetch_add(documents, Ordering::Relaxed);
        Ok(seq)
    }
}
