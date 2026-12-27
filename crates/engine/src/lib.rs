//! Ties the log, the indexes and the cache into one search service.
//!
//! The engine holds no state that matters. Everything in memory is a cache of
//! object storage, so killing the process loses nothing that was acknowledged.

mod compact;
mod docstore;
mod env;
mod namespace;
mod objects;
mod raw;
mod search;
mod segment;
mod snapshot;
mod tail_text;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::Ordering},
    time::Duration,
};

use async_trait::async_trait;
use coldseek_core::{
    Document, Error, Manifest, Result, WalOp,
    keys::Namespace,
    service::{NamespaceStats, SearchRequest, SearchResponse, SearchService, WriteAck},
};
use coldseek_storage::{BlockCache, WalConfig};
use object_store::ObjectStore;

pub use compact::CompactReport;
pub use docstore::StoredDoc;
pub use env::Env;
use namespace::NamespaceState;
pub use search::FUSION_DEPTH;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub dim: usize,
    pub cache_bytes: u64,
    pub default_probes: usize,
    /// Rows reranked with int8 vectors, or twice the result count if that is more.
    pub rerank: usize,
    pub wal: WalConfig,
    /// Compact in the background after this many WAL entries. `None` disables it.
    pub compact_after: Option<u64>,
    /// Or after this many documents, since one entry can hold a thousand. Until
    /// then every search scans them one by one.
    pub compact_after_docs: u64,
    /// Segments up to this size are merged once there are `merge_fanin` of them.
    pub merge_max_rows: u32,
    pub merge_fanin: usize,
    /// How long replaced files stay, for readers still using the old manifest.
    pub retire_grace: Duration,
    /// Log entries kept behind the indexed point, so a writer that is merely slow
    /// is not mistaken for one that wrote to a deleted position. That mistake would
    /// be harmless, since repeated batches are skipped, but costs another append.
    pub wal_keep: u64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            dim: 256,
            cache_bytes: 128 << 20,
            default_probes: 32,
            rerank: 40,
            wal: WalConfig::default(),
            compact_after: Some(32),
            compact_after_docs: 4_000,
            merge_max_rows: 20_000,
            merge_fanin: 6,
            retire_grace: Duration::from_secs(15 * 60),
            wal_keep: 64,
        }
    }
}

pub struct Engine {
    store: Arc<dyn ObjectStore>,
    cfg: EngineConfig,
    cache: BlockCache,
    env: Env,
    namespaces: Namespaces,
}

type Namespaces = Mutex<HashMap<Namespace, Arc<NamespaceState>>>;

fn lock(namespaces: &Namespaces) -> MutexGuard<'_, HashMap<Namespace, Arc<NamespaceState>>> {
    namespaces.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Engine {
    pub fn new(store: Arc<dyn ObjectStore>, cfg: EngineConfig) -> Self {
        Self::with_env(store, cfg, Env::default())
    }

    pub fn with_env(store: Arc<dyn ObjectStore>, cfg: EngineConfig, env: Env) -> Self {
        let cache = BlockCache::new(store.clone(), cfg.cache_bytes);
        Self { store, cfg, cache, env, namespaces: Mutex::new(HashMap::new()) }
    }

    /// Builds one segment straight from documents, bypassing the WAL. For the
    /// first load of a new namespace only.
    pub async fn bulk_load(&self, ns: &Namespace, docs: Vec<Document>) -> Result<()> {
        let state = self.fresh_state(ns);
        if state.manifests.load().await?.is_some() {
            return Err(Error::Conflict(format!("namespace {} already exists", ns.as_str())));
        }
        let dim = self.cfg.dim;
        let docs = docs.into_iter().map(|d| d.validated(dim)).collect::<Result<Vec<_>>>()?;
        let keep_raw = docs.len() as u64 <= compact::mergeable(&self.cfg);
        let built = compact::build_off_thread(&self.env, docs, dim, keep_raw).await?;
        let mut uploaded = Vec::new();
        let meta = match segment::upload(&self.store, ns, self.env.random_id(), built, &mut uploaded).await {
            Ok(meta) => meta,
            Err(e) => {
                objects::delete_all(&self.store, uploaded).await;
                return Err(e);
            }
        };
        let manifest = Manifest { segments: vec![meta], ..Manifest::empty(dim as u32) };
        let created = state.manifests.create(&manifest).await;
        if let Err(Error::Conflict(_)) = &created {
            compact::discard_unreferenced(&state, uploaded).await;
        }
        created.map(|_| ())
    }

    /// Indexes everything written so far. Also runs by itself, see `compact_after`.
    pub async fn compact(&self, ns: &Namespace) -> Result<CompactReport> {
        compact::compact(&self.state(ns)).await
    }

    /// Looks one document up by id, with the same consistency as a search.
    pub async fn get(&self, ns: &Namespace, id: &str) -> Result<Option<StoredDoc>> {
        let state = self.state(ns);
        let snap = state.latest().await?;
        if let Some(d) = snap.tail_docs().find(|d| d.id == id) {
            return Ok(Some(search::stored(d)));
        }
        for s in &snap.segments {
            if let Some(row) = s.open.docs.row_of(id).filter(|row| !s.dead.contains(*row)) {
                let found = match s.open.docs.fetch(&self.cache.reader(false), &[row]).await {
                    Ok(mut found) => found.pop(),
                    Err(e) => return Err(state.explain_missing(e, snap.manifest.epoch).await),
                };
                // Rows are looked up by a hash of the id.
                return Ok(found.filter(|d| d.id == id));
            }
        }
        Ok(None)
    }

    /// Bytes held by the parts of open indexes that stay in memory.
    pub fn index_memory_bytes(&self) -> usize {
        let open: Vec<_> = lock(&self.namespaces).values().cloned().collect();
        open.iter().filter_map(|s| s.cached()).map(|s| s.memory_bytes()).sum()
    }

    fn fresh_state(&self, ns: &Namespace) -> Arc<NamespaceState> {
        Arc::new(NamespaceState::new(
            ns.clone(),
            self.store.clone(),
            self.cache.clone(),
            self.cfg.clone(),
            self.env.clone(),
        ))
    }

    /// The shared state of a namespace, whether or not that exists. Concurrent
    /// first requests must share one, or each would load every index.
    ///
    /// A new name takes the place of those that turned out not to exist and that
    /// no request uses any more, so made-up names can't fill the memory.
    fn state(&self, ns: &Namespace) -> Arc<NamespaceState> {
        let mut open = lock(&self.namespaces);
        if let Some(state) = open.get(ns) {
            return state.clone();
        }
        open.retain(|_, state| state.exists() || Arc::strong_count(state) > 1);
        open.entry(ns.clone()).or_insert_with(|| self.fresh_state(ns)).clone()
    }

    fn maybe_compact(&self, state: &Arc<NamespaceState>, seq: u64) {
        let indexed = state.cached().map_or(0, |s| s.manifest.wal_indexed);
        let documents = state.unindexed.load(Ordering::Relaxed);
        let due = |n| seq.saturating_sub(indexed) >= n || documents >= self.cfg.compact_after_docs;
        let due = self.cfg.compact_after.is_some_and(due);
        if due && state.compacting.try_lock().is_ok() {
            compact::spawn(state.clone());
        }
    }
}

#[async_trait]
impl SearchService for Engine {
    async fn upsert(&self, ns: &Namespace, docs: Vec<Document>) -> Result<WriteAck> {
        let state = self.state(ns);
        let seq = state.upsert(docs).await?;
        self.maybe_compact(&state, seq);
        Ok(WriteAck { seq })
    }

    async fn delete(&self, ns: &Namespace, ids: Vec<String>) -> Result<WriteAck> {
        let state = self.state(ns);
        // Appending would create the namespace.
        if !state.exists() {
            state.latest().await?;
        }
        let seq = state.append(ids.into_iter().map(WalOp::Delete).collect()).await?;
        self.maybe_compact(&state, seq);
        Ok(WriteAck { seq })
    }

    async fn search(&self, ns: &Namespace, req: SearchRequest) -> Result<SearchResponse> {
        search::search(&self.state(ns), req).await
    }

    async fn stats(&self, ns: &Namespace) -> Result<NamespaceStats> {
        let state = self.state(ns);
        let snap = state.latest().await?;
        Ok(NamespaceStats {
            namespace: ns.as_str().into(),
            documents: snap.documents(),
            segments: snap.segments.len() as u32,
            wal_entries: snap.entries.len() as u64,
            epoch: snap.manifest.epoch,
            dim: snap.manifest.dim,
        })
    }

    async fn drop_cache(&self) {
        self.cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;

    #[tokio::test]
    async fn names_that_do_not_exist_are_forgotten() {
        let e = Engine::new(Arc::new(InMemory::new()), EngineConfig { dim: 2, ..EngineConfig::default() });
        for i in 0..5 {
            let ns = Namespace::new(&format!("made-up-{i}")).unwrap();
            assert!(matches!(e.stats(&ns).await, Err(Error::NotFound(_))));
            assert!(matches!(e.delete(&ns, vec!["x".into()]).await, Err(Error::NotFound(_))));
        }
        assert_eq!(lock(&e.namespaces).len(), 1, "only the last one asked for");

        let gone = Namespace::new("asked-for-by-many").unwrap();
        futures::future::join_all((0..20).map(|_| e.stats(&gone))).await;
        assert_eq!(lock(&e.namespaces).len(), 1);

        let ns = Namespace::new("real").unwrap();
        let doc = Document {
            id: "1".into(),
            vector: vec![1.0, 0.0],
            title: "t".into(),
            text: "x".into(),
            attrs: Default::default(),
        };
        e.upsert(&ns, vec![doc]).await.unwrap();
        assert_eq!(lock(&e.namespaces).len(), 1);
    }
}
