//! The engine as its callers see it. The server depends on this trait, so its
//! handlers can be tested without an index. These types are also the JSON API.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{Attrs, Document, Error, Filter, Result, keys::Namespace};

pub const MAX_K: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Hybrid,
    Vector,
    Text,
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub mode: Mode,
    /// Raw query text for BM25. Required unless the mode is `Vector`.
    pub text: String,
    /// Query embedding. Required unless the mode is `Text`.
    pub vector: Option<Vec<f32>>,
    pub k: usize,
    pub filter: Option<Filter>,
    /// Clusters to probe per segment. `None` uses the engine default.
    pub probes: Option<usize>,
    /// Skip the block cache for this query, to show what a cold one costs.
    pub fresh: bool,
}

impl SearchRequest {
    pub fn validate(&self) -> Result<()> {
        if self.k == 0 || self.k > MAX_K {
            return Err(Error::invalid(format!("k must be 1..={MAX_K}")));
        }
        if self.mode != Mode::Text && self.vector.is_none() {
            return Err(Error::invalid("this mode needs a query vector"));
        }
        if self.mode != Mode::Vector && self.text.trim().is_empty() {
            return Err(Error::invalid("query text is empty"));
        }
        self.filter.as_ref().map_or(Ok(()), Filter::validate)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: String,
    pub score: f32,
    pub title: String,
    pub text: String,
    pub attrs: Attrs,
    /// 1-based rank in each list before fusion, if the document appeared there.
    pub vector_rank: Option<u32>,
    pub text_rank: Option<u32>,
}

/// One call to storage. Entries sharing a `trip` ran concurrently.
///
/// The exception is `freshness`: one entry for a short chain of requests, which
/// usually runs beside the search and so shares trip 1 with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageRead {
    pub trip: u32,
    /// Which part of the query asked: "freshness", "open", "codes", "postings", "rerank", "docs", ...
    pub stage: String,
    pub key: String,
    pub requests: u32,
    pub bytes: u64,
    pub cache_hits: u32,
    pub start_us: u64,
    pub took_us: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryTrace {
    pub total_us: u64,
    /// The longest chain of storage requests that each had to wait for the one
    /// before. This decides latency, so it counts steps and not requests.
    pub round_trips: u32,
    pub bytes_fetched: u64,
    pub reads: Vec<StorageRead>,
    pub vectors_scanned: u64,
    pub wal_docs_scanned: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<SearchHit>,
    pub trace: QueryTrace,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespaceStats {
    pub namespace: String,
    pub documents: u64,
    pub segments: u32,
    pub wal_entries: u64,
    pub epoch: u64,
    pub dim: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteAck {
    /// WAL position. The write is durable in object storage at this point.
    pub seq: u64,
}

#[async_trait]
pub trait SearchService: Send + Sync + 'static {
    async fn upsert(&self, ns: &Namespace, docs: Vec<Document>) -> Result<WriteAck>;
    async fn delete(&self, ns: &Namespace, ids: Vec<String>) -> Result<WriteAck>;
    async fn search(&self, ns: &Namespace, req: SearchRequest) -> Result<SearchResponse>;
    async fn stats(&self, ns: &Namespace) -> Result<NamespaceStats>;
    /// Empties the block cache, so the next query runs cold.
    async fn drop_cache(&self);
}
