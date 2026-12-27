//! What happens between the start of the process and the first visitor.

use std::{
    io,
    time::{Duration, Instant},
};

use tokio::runtime::{Builder, Runtime};

use crate::{search, state::AppState};

/// Scoring a search holds the thread it runs on. Tokio starts one thread per CPU,
/// and counts a tenth of a CPU as one, so a single search would keep health checks
/// and timeouts waiting for all of its computing. More threads add no computing
/// power, but let the operating system take turns between them.
const MIN_THREADS: usize = 4;
const KEEP_BOOKS_EVERY: Duration = Duration::from_secs(10);

pub fn runtime(cpus: usize) -> io::Result<Runtime> {
    Builder::new_multi_thread().worker_threads(cpus.max(MIN_THREADS)).enable_all().build()
}

/// Opens the namespace of the demo, so that the first visitor after a wake-up
/// finds it open. One who comes sooner shares the work already under way.
///
/// If it fails the server carries on. The next search tries again, and reports
/// the problem to whoever sent it.
pub async fn open_namespace(state: &AppState) {
    let namespace = state.shown_namespace();
    let started = Instant::now();
    let opened = search::read_stats(state, namespace, false).await;
    let (namespace, took_ms) = (namespace.as_str(), started.elapsed().as_millis() as u64);
    match opened {
        Ok(stats) => {
            state.set_open();
            tracing::info!(namespace, documents = stats.documents, took_ms, "namespace opened");
        }
        Err(error) => tracing::warn!(namespace, reason = error.code, took_ms, "namespace not opened in advance"),
    }
}

/// Keeps the ledger of the budget close to the truth while nobody searches.
pub async fn keep_books(state: &AppState) -> ! {
    let backend = state.backend().await;
    loop {
        tokio::time::sleep(KEEP_BOOKS_EVERY).await;
        state.budget().catch_up(backend.usage.as_ref()).await;
    }
}

/// Returns what is left of the budget's portion, after the last request.
pub async fn close_books(state: &AppState) {
    if state.is_ready() {
        state.budget().give_back(state.backend().await.usage.as_ref()).await;
    }
}
