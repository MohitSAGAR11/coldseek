//! The runtime, and the work done before the first visitor.

mod common;

use std::time::{Duration, Instant};

use axum::http::{Method, StatusCode};
use coldseek_core::Error;
use coldseek_server::{
    budget::{MIN_READS_PER_MONTH, RESERVE},
    startup::{open_namespace, runtime},
};
use common::{App, Behave, METERED, SECRET, app_with, request};
use serde_json::json;

fn tight(behave: Behave) -> App {
    app_with(behave, |config| config.limits.storage_reads_per_month = MIN_READS_PER_MONTH)
}

async fn cost_of_opening(app: &App) -> i64 {
    let before = app.state.budget().available();
    open_namespace(&app.state).await;
    before - app.state.budget().available()
}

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

#[tokio::test]
async fn the_namespace_is_opened_before_anyone_asks_and_paid_for() {
    let app = tight(Behave::Answer);
    assert_eq!(cost_of_opening(&app).await, METERED as i64);
    assert_eq!(app.engine.opened.lock().unwrap().iter().map(|ns| ns.as_str()).collect::<Vec<_>>(), ["arxiv"]);
}

#[tokio::test]
async fn a_namespace_that_cannot_be_opened_does_not_stop_the_server() {
    let cases: [(fn() -> Error, u64); 2] =
        [(|| Error::NotFound(SECRET.into()), METERED), (|| Error::Storage(SECRET.into()), RESERVE)];
    for (error, cost) in cases {
        let app = tight(Behave::Fail(error));
        assert_eq!(cost_of_opening(&app).await, cost as i64);
        assert_eq!(app.send(request(Method::GET, "/healthz", "")).await.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn nothing_is_opened_on_an_empty_budget() {
    let app = tight(Behave::Answer);
    app.search(json!({"query": "q", "mode": "text"}).to_string()).await;
    assert_eq!(cost_of_opening(&app).await, 0);
    assert!(app.engine.opened.lock().unwrap().is_empty());
}
