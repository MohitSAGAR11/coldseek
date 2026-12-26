//! Ties the log, the indexes and the cache into one search service.

use std::sync::Arc;

use async_trait::async_trait;
use coldseek_core::{
    Document, Result,
    keys::Namespace,
    service::{NamespaceStats, SearchRequest, SearchResponse, SearchService, WriteAck},
};
use object_store::ObjectStore;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub dim: usize,
    pub cache_bytes: u64,
    pub default_probes: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self { dim: 256, cache_bytes: 128 << 20, default_probes: 32 }
    }
}

pub struct Engine {}

impl Engine {
    pub fn new(_store: Arc<dyn ObjectStore>, _cfg: EngineConfig) -> Self {
        todo!("supervisor")
    }
    /// Builds one segment straight from documents, bypassing the WAL. For the
    /// first load of a new namespace only.
    pub async fn bulk_load(&self, _ns: &Namespace, _docs: Vec<Document>) -> Result<()> {
        todo!("supervisor")
    }
}

#[async_trait]
impl SearchService for Engine {
    async fn upsert(&self, _ns: &Namespace, _docs: Vec<Document>) -> Result<WriteAck> {
        todo!("supervisor")
    }
    async fn delete(&self, _ns: &Namespace, _ids: Vec<String>) -> Result<WriteAck> {
        todo!("supervisor")
    }
    async fn search(&self, _ns: &Namespace, _req: SearchRequest) -> Result<SearchResponse> {
        todo!("supervisor")
    }
    async fn stats(&self, _ns: &Namespace) -> Result<NamespaceStats> {
        todo!("supervisor")
    }
    async fn drop_cache(&self) {
        todo!("supervisor")
    }
}
