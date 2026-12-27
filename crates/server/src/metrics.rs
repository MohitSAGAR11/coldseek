//! Prometheus metrics. Labels only take values from fixed sets, never from the
//! request, so a stranger can't make the registry grow.

use std::{fmt, sync::atomic::AtomicU64, time::Duration};

use axum::{
    extract::State,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use coldseek_core::service::{Mode, QueryTrace};
use prometheus_client::{
    encoding::{EncodeLabelSet, text::encode},
    metrics::{counter::Counter, family::Family, gauge::Gauge, histogram::Histogram},
    registry::{Registry, Unit},
};

use crate::{
    budget::{Budget, Period},
    error::ApiError,
    state::AppState,
};

const CONTENT_TYPE: &str = "application/openmetrics-text; version=1.0.0; charset=utf-8";
/// Seconds. A warm query takes milliseconds, a cold one several round trips.
const LATENCY_BUCKETS: [f64; 12] = [0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0];

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct HttpLabels {
    method: &'static str,
    route: String,
    status: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct SearchLabels {
    mode: &'static str,
    outcome: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct LimitLabels {
    limit: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, EncodeLabelSet)]
struct BudgetLabels {
    period: &'static str,
    unit: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub enum SearchOutcome {
    Answered,
    Failed,
}

pub struct Metrics {
    registry: Registry,
    http: Family<HttpLabels, Counter>,
    searches: Family<SearchLabels, Histogram, fn() -> Histogram>,
    rate_limited: Family<LimitLabels, Counter>,
    shed: Counter,
    storage_requests: Counter,
    storage_bytes: Counter,
    storage_reads: Counter,
    storage_read_bytes: Counter,
    budget: Family<BudgetLabels, Gauge>,
    bytes_sent: Gauge<u64, AtomicU64>,
    resident: Gauge<u64, AtomicU64>,
}

fn latency_histogram() -> Histogram {
    Histogram::new(LATENCY_BUCKETS)
}

impl Metrics {
    pub fn new() -> Self {
        let mut registry = Registry::with_prefix("coldseek");
        let metrics = Self {
            http: Family::default(),
            searches: Family::new_with_constructor(latency_histogram),
            rate_limited: Family::default(),
            shed: Counter::default(),
            storage_requests: Counter::default(),
            storage_bytes: Counter::default(),
            storage_reads: Counter::default(),
            storage_read_bytes: Counter::default(),
            budget: Family::default(),
            bytes_sent: Gauge::default(),
            resident: Gauge::default(),
            registry: Registry::default(),
        };
        registry.register("http_requests", "Requests by route and status", metrics.http.clone());
        let help = "Search time, including embedding";
        registry.register_with_unit("search_duration", help, Unit::Seconds, metrics.searches.clone());
        registry.register("rate_limited", "Requests refused by a rate limit", metrics.rate_limited.clone());
        registry.register("searches_shed", "Searches refused because too many were running", metrics.shed.clone());
        let help = "Object store requests made by searches";
        registry.register("storage_requests", help, metrics.storage_requests.clone());
        let help = "Bytes searches fetched from the object store";
        registry.register_with_unit("storage_fetched", help, Unit::Bytes, metrics.storage_bytes.clone());
        let help = "Objects and ranges read from the object store, for any reason";
        registry.register("storage_reads", help, metrics.storage_reads.clone());
        let help = "Bytes downloaded from the object store, for any reason";
        registry.register_with_unit("storage_read", help, Unit::Bytes, metrics.storage_read_bytes.clone());
        let help = "What is left of the free plans, by this server's reckoning";
        registry.register("budget_left", help, metrics.budget.clone());
        let help = "Bytes sent since the start, by the kernel's count if it can be read";
        registry.register("process_sent_bytes", help, metrics.bytes_sent.clone());
        let help = "Resident memory, 0 where the system doesn't report it";
        registry.register_with_unit("process_resident_memory", help, Unit::Bytes, metrics.resident.clone());
        Self { registry, ..metrics }
    }

    pub fn http(&self, method: &Method, route: &str, status: StatusCode) {
        let labels = HttpLabels { method: known_method(method), route: route.to_owned(), status: status.as_u16() };
        self.http.get_or_create(&labels).inc();
    }

    pub fn search(&self, mode: Mode, outcome: SearchOutcome, took: Duration) {
        let mode = match mode {
            Mode::Hybrid => "hybrid",
            Mode::Vector => "vector",
            Mode::Text => "text",
        };
        let outcome = match outcome {
            SearchOutcome::Answered => "answered",
            SearchOutcome::Failed => "failed",
        };
        self.searches.get_or_create(&SearchLabels { mode, outcome }).observe(took.as_secs_f64());
    }

    pub fn storage(&self, trace: &QueryTrace) {
        self.storage_requests.inc_by(requests(trace));
        self.storage_bytes.inc_by(trace.bytes_fetched);
    }

    pub fn rate_limited(&self, limit: &'static str) {
        self.rate_limited.get_or_create(&LimitLabels { limit }).inc();
    }

    /// Shared with the store that counts into it.
    pub fn storage_reads(&self) -> &Counter {
        &self.storage_reads
    }

    pub fn storage_read_bytes(&self) -> &Counter {
        &self.storage_read_bytes
    }

    pub fn shed(&self) {
        self.shed.inc();
    }

    fn show_budget(&self, budget: &Budget) {
        let show = |period, unit, left: u64| {
            let left = i64::try_from(left).unwrap_or(i64::MAX);
            self.budget.get_or_create(&BudgetLabels { period, unit }).set(left);
        };
        show("5_minutes", "reads", budget.left_in_window());
        for (period, left) in budget.left().into_iter().flatten() {
            let period = match period {
                Period::Day => "day",
                Period::Month => "month",
            };
            show(period, "reads", left.reads);
            show(period, "bytes_sent", left.sent);
            show(period, "bytes_fetched", left.fetched);
        }
    }

    fn render(&self) -> Result<String, fmt::Error> {
        self.resident.set(resident_bytes().unwrap_or_default());
        let mut text = String::new();
        encode(&mut text, &self.registry)?;
        Ok(text)
    }
}

/// What a search cost, in requests to the object store.
pub fn requests(trace: &QueryTrace) -> u64 {
    trace.reads.iter().map(|read| u64::from(read.requests)).sum()
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

/// A method is an arbitrary token chosen by the client.
fn known_method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::DELETE => "DELETE",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        _ => "other",
    }
}

/// The free plan kills the process at 512 MB, so this is the number to watch.
fn resident_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?;
    line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok().map(|kib| kib * 1024)
}

pub async fn handle(State(state): State<AppState>) -> Response {
    let metrics = state.metrics();
    metrics.show_budget(state.budget());
    metrics.bytes_sent.set(state.traffic().sent(metrics.storage_reads().get()));
    match metrics.render() {
        Ok(text) => ([(header::CONTENT_TYPE, CONTENT_TYPE)], text).into_response(),
        Err(error) => {
            tracing::error!(%error, "metrics could not be encoded");
            ApiError::internal().into_response()
        }
    }
}
