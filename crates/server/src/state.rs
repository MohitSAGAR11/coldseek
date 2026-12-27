//! What every handler shares.

use std::sync::Arc;

use coldseek_core::{Result, keys::Namespace, service::SearchService};
use coldseek_embed::Embedder;
use tokio::sync::{Semaphore, SetOnce};

use crate::{
    auth::AdminToken,
    budget::StorageBudget,
    config::{Config, Limits},
    metrics::Metrics,
    rate_limit::RateLimiter,
};

/// The part of `Embedder` the server uses, so tests don't need a model on disk.
pub trait TextEmbedder: Send + Sync + 'static {
    fn dim(&self) -> usize;
    fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
}

impl TextEmbedder for Embedder {
    fn dim(&self) -> usize {
        Embedder::dim(self)
    }
    fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Embedder::encode(self, texts)
    }
}

#[derive(Clone)]
pub struct Backend {
    pub service: Arc<dyn SearchService>,
    pub embedder: Arc<dyn TextEmbedder>,
}

#[derive(Clone)]
pub struct AppState(Arc<Shared>);

struct Shared {
    /// Filled in after the port is open, because loading the model takes a while
    /// on a tenth of a CPU and the first visitor is already waiting.
    backend: SetOnce<Backend>,
    admin_token: Option<AdminToken>,
    mcp_namespace: Namespace,
    limits: Limits,
    limiter: RateLimiter,
    budget: Arc<StorageBudget>,
    search_slots: Arc<Semaphore>,
    write_slots: Arc<Semaphore>,
    metrics: Metrics,
}

impl AppState {
    pub fn new(config: &Config) -> Self {
        let limits = config.limits.clone();
        let metrics = Metrics::new();
        Self(Arc::new(Shared {
            backend: SetOnce::new(),
            admin_token: config.admin_token.clone(),
            mcp_namespace: config.mcp_namespace.clone(),
            limiter: RateLimiter::new(limits.rates.clone(), limits.tracked_clients),
            search_slots: Arc::new(Semaphore::new(limits.concurrent_searches)),
            write_slots: Arc::new(Semaphore::new(limits.concurrent_writes)),
            budget: Arc::new(StorageBudget::new(limits.storage_reads_per_month, metrics.storage_reads().clone())),
            metrics,
            limits,
        }))
    }

    /// Later calls are ignored: there is one backend for the life of the process.
    pub fn set_backend(&self, backend: Backend) {
        if self.0.backend.set(backend).is_err() {
            tracing::warn!("the backend was already set");
        }
    }
    pub fn is_ready(&self) -> bool {
        self.0.backend.initialized()
    }
    /// Waits for startup to finish. The request timeout bounds the wait.
    pub async fn backend(&self) -> &Backend {
        self.0.backend.wait().await
    }
    pub fn admin_token(&self) -> Option<&AdminToken> {
        self.0.admin_token.as_ref()
    }
    pub fn mcp_namespace(&self) -> &Namespace {
        &self.0.mcp_namespace
    }
    pub fn limits(&self) -> &Limits {
        &self.0.limits
    }
    pub fn limiter(&self) -> &RateLimiter {
        &self.0.limiter
    }
    pub fn budget(&self) -> &Arc<StorageBudget> {
        &self.0.budget
    }
    pub fn search_slots(&self) -> &Arc<Semaphore> {
        &self.0.search_slots
    }
    pub fn write_slots(&self) -> &Arc<Semaphore> {
        &self.0.write_slots
    }
    pub fn metrics(&self) -> &Metrics {
        &self.0.metrics
    }
}
