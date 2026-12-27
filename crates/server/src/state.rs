//! What every handler shares.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use coldseek_core::{Result, keys::Namespace, service::SearchService};
use coldseek_embed::Embedder;
use object_store::ObjectStore;
use tokio::sync::{Semaphore, SetOnce};

use crate::{
    auth::AdminToken,
    budget::{Budget, Clock, Meters},
    config::{Config, Limits},
    meter::Meter,
    metrics::Metrics,
    rate_limit::RateLimiter,
    traffic::Traffic,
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
    /// Where the budget keeps its ledger.
    pub usage: Arc<dyn ObjectStore>,
}

#[derive(Clone)]
pub struct AppState(Arc<Shared>);

struct Shared {
    /// Filled in after the port is open, because loading the model takes a while
    /// on a tenth of a CPU and the first visitor is already waiting.
    backend: SetOnce<Backend>,
    opened: AtomicBool,
    admin_token: Option<AdminToken>,
    shown_namespace: Namespace,
    limits: Limits,
    limiter: RateLimiter,
    budget: Budget,
    storage: Meter,
    traffic: Arc<Traffic>,
    search_slots: Arc<Semaphore>,
    write_slots: Arc<Semaphore>,
    metrics: Metrics,
}

impl AppState {
    pub fn new(config: &Config) -> Self {
        Self::with(config, Arc::new(Traffic::new()), Arc::new(SystemTime::now))
    }

    pub fn with(config: &Config, traffic: Arc<Traffic>, clock: Clock) -> Self {
        let limits = config.limits.clone();
        let metrics = Metrics::new();
        let storage = Meter::new(metrics.storage_reads().clone(), metrics.storage_read_bytes().clone(), clock.clone());
        let meters = Meters { storage: storage.clone(), traffic: traffic.clone() };
        Self(Arc::new(Shared {
            backend: SetOnce::new(),
            opened: AtomicBool::new(false),
            admin_token: config.admin_token.clone(),
            shown_namespace: config.shown_namespace.clone(),
            limiter: RateLimiter::new(limits.rates.clone(), limits.tracked_clients),
            search_slots: Arc::new(Semaphore::new(limits.concurrent_searches)),
            write_slots: Arc::new(Semaphore::new(limits.concurrent_writes)),
            budget: Budget::new(limits.per_month, limits.reads_per_window, meters, clock),
            storage,
            traffic,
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
    /// Whether the namespace of the demo was opened in advance.
    pub fn is_open(&self) -> bool {
        self.0.opened.load(Ordering::Relaxed)
    }
    pub fn set_open(&self) {
        self.0.opened.store(true, Ordering::Relaxed);
    }
    pub fn admin_token(&self) -> Option<&AdminToken> {
        self.0.admin_token.as_ref()
    }
    pub fn shown_namespace(&self) -> &Namespace {
        &self.0.shown_namespace
    }
    pub fn limits(&self) -> &Limits {
        &self.0.limits
    }
    pub fn limiter(&self) -> &RateLimiter {
        &self.0.limiter
    }
    pub fn budget(&self) -> &Budget {
        &self.0.budget
    }
    /// What has been read from object storage.
    pub fn storage(&self) -> &Meter {
        &self.0.storage
    }
    pub fn traffic(&self) -> &Traffic {
        &self.0.traffic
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
