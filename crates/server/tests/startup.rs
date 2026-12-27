//! The runtime, and the work done before the first visitor.

mod common;

use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use coldseek_core::Error;
use coldseek_server::{
    budget::Ledger,
    startup::{close_books, open_namespace, runtime},
};
use common::{App, Behave, METERED, SECRET, app, app_with, request, starting_app};
use futures::StreamExt;
use object_store::ObjectStoreExt;
use serde_json::json;

/// Scoring a search holds its thread. Tokio alone would start one thread for a
/// tenth of a CPU, and everything else would wait for the search.
#[test]
fn a_health_check_is_answered_while_searches_compute() {
    const COMPUTING: Duration = Duration::from_secs(2);
    let runtime = runtime(1).unwrap();
    let answered_after = runtime.block_on(async {
        let app = std::sync::Arc::new(app_with(Behave::Compute(COMPUTING), |_| {}));
        for _ in 0..3 {
            let app = app.clone();
            let search = async move { app.search(json!({"query": "q", "mode": "text"}).to_string()).await };
            tokio::spawn(search);
        }
        // Not tokio's sleep: its timer would stand still as well, and hide the wait.
        std::thread::sleep(COMPUTING / 10);
        let started = Instant::now();
        let check = {
            let app = app.clone();
            tokio::spawn(async move { app.send(request(Method::GET, "/healthz", "")).await.status })
        };
        assert_eq!(check.await.unwrap(), StatusCode::OK);
        started.elapsed()
    });
    runtime.shutdown_background();
    assert!(answered_after < COMPUTING / 4, "{answered_after:?}");
}

async fn used(app: &App) -> u64 {
    app.state.metrics().storage_reads().get()
}

#[tokio::test]
async fn the_namespace_is_opened_before_anyone_asks_and_paid_for() {
    let app = app();
    open_namespace(&app.state).await;
    assert_eq!(used(&app).await, METERED);
    assert_eq!(app.engine.opened.lock().unwrap().iter().map(|ns| ns.as_str()).collect::<Vec<_>>(), ["arxiv"]);
    let [(_, day), _] = app.state.budget().left().unwrap();
    assert_eq!(day.reads, 1_000_000 - METERED);
}

#[tokio::test]
async fn a_namespace_that_cannot_be_opened_does_not_stop_the_server() {
    let errors: [fn() -> Error; 2] = [|| Error::NotFound(SECRET.into()), || Error::Storage(SECRET.into())];
    for error in errors {
        let app = app_with(Behave::Fail(error), |_| {});
        open_namespace(&app.state).await;
        assert_eq!(app.send(request(Method::GET, "/healthz", "")).await.status, StatusCode::OK);
    }
}

/// Opening downloads 45 MB, which a tenth of a CPU also has to decrypt.
#[tokio::test(start_paused = true)]
async fn a_visitor_who_comes_during_the_opening_may_wait_longer() {
    let app = starting_app(Behave::Take(Duration::from_secs(30)), |_| {});
    app.finish_starting();
    let search = async || app.search(json!({"query": "q", "mode": "text"}).to_string()).await.status;
    assert_eq!(search().await, StatusCode::OK);
    open_namespace(&app.state).await;
    assert_eq!(search().await, StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test]
async fn nothing_is_opened_on_an_empty_budget() {
    let app = app_with(Behave::Answer, |config| config.limits.per_month.reads = 0);
    open_namespace(&app.state).await;
    assert!(app.engine.opened.lock().unwrap().is_empty());
}

/// What a clean stop gives back is there for the next server.
#[tokio::test]
async fn stopping_returns_the_rest_of_the_portion() {
    let app = app();
    open_namespace(&app.state).await;
    close_books(&app.state).await;
    let listed: Vec<_> = app.usage.list(None).map(|object| object.unwrap().location).collect().await;
    let ledger = app.usage.get(&listed[0]).await.unwrap().bytes().await.unwrap();
    let ledger: Ledger = serde_json::from_slice(&ledger).unwrap();
    assert_eq!((listed.len(), ledger.month.reads), (1, METERED));
    // Before the model is loaded there is nothing to return, and nothing to wait for.
    close_books(&starting_app(Behave::Answer, |_| {}).state).await;
}
