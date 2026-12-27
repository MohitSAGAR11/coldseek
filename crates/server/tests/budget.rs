//! The limit on what anonymous callers can make object storage cost.

mod common;

use std::{
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};

use axum::http::{Method, StatusCode};
use coldseek_core::{
    Attrs, Document, Error,
    keys::Namespace,
    service::{Mode, SearchRequest, SearchService},
};
use coldseek_engine::{Engine, EngineConfig};
use coldseek_server::{
    Config,
    budget::{Allowance, MIN_READS_PER_MONTH, RESERVE},
    meter::MeteredStore,
    metrics::requests,
};
use common::{App, Behave, METERED, Reply, SECRET, TRACED, app_with, from_visitor, request, with_header};
use object_store::memory::InMemory;
use prometheus_client::metrics::counter::Counter;
use serde_json::json;

const MINUTE: Duration = Duration::from_secs(60);
const LONGEST_MONTH: Duration = Duration::from_secs(31 * 24 * 60 * 60);

/// The smallest budget there is: room for one search, with nothing to spare. It
/// earns a read every 3 seconds, too slow to disturb what a test counts.
fn tight(behave: Behave) -> App {
    app_with(behave, |config| config.limits.storage_reads_per_month = MIN_READS_PER_MONTH)
}

/// Each one from a different visitor, so that only the shared budget applies.
async fn search(app: &App, visitor: usize) -> Reply {
    let body = json!({"query": "q", "mode": "text"}).to_string();
    app.send(from_visitor(&format!("203.0.113.{visitor}"), Method::POST, "/v1/ns/arxiv/search", body)).await
}

/// How much `action` costs.
async fn charged<T>(app: &App, action: impl Future<Output = T>) -> (T, i64) {
    let before = app.state.budget().available();
    let result = action.await;
    (result, before - app.state.budget().available())
}

fn assert_used_up(reply: &Reply) {
    assert_eq!((reply.status, reply.code().as_str()), (StatusCode::TOO_MANY_REQUESTS, "budget_used_up"));
    let wait: u64 = reply.header("retry-after").unwrap().parse().unwrap();
    assert!(wait >= 1);
    let message = reply.json()["error"]["message"].as_str().unwrap().to_owned();
    assert!(message.contains("storage") && message.contains(&format!("{wait} s")), "{message}");
}

#[tokio::test]
async fn a_search_is_charged_what_its_trace_reports() {
    let app = tight(Behave::Answer);
    assert_eq!(charged(&app, search(&app, 1)).await.1, i64::from(TRACED));
}

#[tokio::test]
async fn searches_are_refused_once_the_budget_is_used_up() {
    let app = tight(Behave::Answer);
    assert_eq!(search(&app, 1).await.status, StatusCode::OK);
    assert_used_up(&search(&app, 2).await);
    assert_eq!(app.engine.searches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_wait_is_the_time_it_takes_to_earn_what_is_missing() {
    let app = tight(Behave::Answer);
    search(&app, 1).await;
    let wait: u64 = search(&app, 2).await.header("retry-after").unwrap().parse().unwrap();
    let per_read = LONGEST_MONTH.as_secs() / MIN_READS_PER_MONTH;
    assert!((wait as i64 - (u64::from(TRACED) * per_read) as i64).abs() <= per_read as i64, "{wait}");
}

#[tokio::test]
async fn the_mcp_tool_shares_the_budget() {
    let call = || {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                          "params": {"name": "search_papers", "arguments": {"query": "cold storage"}}});
        let accept = "application/json, text/event-stream";
        let request = with_header(request(Method::POST, "/mcp", body.to_string()), "accept", accept);
        with_header(request, "host", "coldseek.onrender.com")
    };
    let app = tight(Behave::Answer);
    let (reply, cost) = charged(&app, app.send(call())).await;
    assert_eq!((reply.json()["result"]["isError"].as_bool(), cost), (Some(false), i64::from(TRACED)), "{}", reply.text);
    let refused = app.send(call()).await.json();
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(refused["result"]["content"][0]["text"].as_str().unwrap().contains("storage"), "{refused}");
}

/// Statistics don't report what they read, so the meter on the store says.
#[tokio::test]
async fn statistics_are_charged_what_they_read() {
    let stats = || request(Method::GET, "/v1/ns/arxiv/stats", "");
    let app = tight(Behave::Answer);
    let (reply, cost) = charged(&app, app.send(stats())).await;
    assert_eq!((reply.status, cost), (StatusCode::OK, METERED as i64));
    assert_used_up(&app.send(stats()).await);
}

#[tokio::test]
async fn a_failed_search_is_charged_for_the_worst() {
    for (metered, expected) in [(3, RESERVE), (RESERVE + 50, RESERVE + 50)] {
        let app = tight(Behave::Fail(|| Error::Storage(SECRET.into())));
        app.engine.metered.store(metered, Ordering::SeqCst);
        let (reply, cost) = charged(&app, search(&app, 1)).await;
        assert_eq!((reply.status, cost), (StatusCode::INTERNAL_SERVER_ERROR, expected as i64));
    }
}

/// Otherwise one cheap request for a made-up name would use up 200.
#[tokio::test]
async fn asking_for_a_missing_namespace_is_charged_what_it_read() {
    let app = tight(Behave::Fail(|| Error::NotFound(SECRET.into())));
    let (reply, cost) = charged(&app, search(&app, 1)).await;
    assert_eq!((reply.status, cost), (StatusCode::NOT_FOUND, METERED as i64));
}

#[tokio::test(start_paused = true)]
async fn a_search_that_times_out_is_charged_for_the_worst() {
    let app = tight(Behave::Take(Duration::from_secs(3600)));
    let (reply, cost) = charged(&app, search(&app, 1)).await;
    assert_eq!((reply.status, cost), (StatusCode::GATEWAY_TIMEOUT, RESERVE as i64));
}

#[tokio::test(start_paused = true)]
async fn a_search_whose_caller_hangs_up_is_charged_for_the_worst() {
    let app = tight(Behave::Take(Duration::from_secs(5)));
    app.engine.metered.store(RESERVE + 30, Ordering::SeqCst);
    let (gone, cost) = charged(&app, tokio::time::timeout(Duration::from_secs(1), search(&app, 1))).await;
    assert!(gone.is_err());
    assert_eq!(cost, (RESERVE + 30) as i64);
}

#[tokio::test]
async fn a_search_that_panics_is_charged_for_the_worst() {
    let app = tight(Behave::Panic);
    let (reply, cost) = charged(&app, search(&app, 1)).await;
    assert_eq!((reply.status, cost), (StatusCode::INTERNAL_SERVER_ERROR, RESERVE as i64));
}

#[tokio::test]
async fn requests_that_never_reach_storage_are_free() {
    let app = tight(Behave::Answer);
    for body in [json!({"query": "zzz"}), json!({"query": "q", "k": 0}), json!({"query": " "})] {
        let (reply, cost) = charged(&app, app.search(body.to_string())).await;
        assert_eq!((reply.status, cost), (StatusCode::BAD_REQUEST, 0), "{body}");
    }
}

/// What a search costs is known only at the end, so each one holds a share until
/// then. Without that, any number could start on the last of the budget.
#[tokio::test(start_paused = true)]
async fn running_searches_hold_their_share_and_return_the_rest() {
    let app = app_with(Behave::Take(Duration::from_secs(2)), |config| {
        config.limits.storage_reads_per_month = 2 * MIN_READS_PER_MONTH;
    });
    let (a, b, c) = tokio::join!(search(&app, 1), search(&app, 2), search(&app, 3));
    assert_eq!([a.status, b.status], [StatusCode::OK; 2]);
    assert_used_up(&c);
    assert_eq!(search(&app, 4).await.status, StatusCode::OK);
}

/// The owner's writes and the health check must work when the demo is used up.
#[tokio::test]
async fn an_empty_budget_stops_nothing_else() {
    let app = tight(Behave::Answer);
    search(&app, 1).await;
    let write = app.admin(Method::DELETE, "/v1/ns/arxiv/documents", json!({"ids": ["a"]}).to_string());
    let (written, cost) = charged(&app, write).await;
    assert_eq!((written.status, cost), (StatusCode::OK, 0));
    assert_eq!(app.send(request(Method::GET, "/healthz", "")).await.status, StatusCode::OK);
}

#[tokio::test]
async fn metrics_show_what_is_left() {
    let app = tight(Behave::Answer);
    let shown = async |name: &str| {
        let text = app.send(request(Method::GET, "/metrics", "")).await.text;
        let line = text.lines().find_map(|line| line.strip_prefix(name).map(str::to_owned));
        line.unwrap_or_else(|| panic!("no {name} in {text}")).trim().parse::<i64>().unwrap()
    };
    assert_eq!(shown("coldseek_storage_budget_available ").await, RESERVE as i64);
    search(&app, 1).await;
    search(&app, 2).await;
    assert_eq!(shown("coldseek_storage_budget_available ").await, RESERVE as i64 - i64::from(TRACED));
    assert_eq!(shown("coldseek_storage_reads_total ").await, METERED as i64);
    assert_eq!(shown("coldseek_rate_limited_total{limit=\"storage_budget\"} ").await, 1);
}

#[test]
fn a_debt_is_paid_off_before_the_next_search() {
    let start = Instant::now();
    let full = Allowance::new(8_000_000, start);
    let burst = full.available(start) as u64;
    let broke = full.reserve(start).unwrap().settle(burst + 1000, start);
    assert_eq!(broke.available(start), -1000);
    let wait = broke.reserve(start).unwrap_err();
    assert!(broke.reserve(start + wait - Duration::from_millis(1)).is_err());
    assert_eq!(broke.reserve(start + wait).unwrap().available(start + wait), 0);
}

/// A caller out for the largest bill, against a host that restarts the server
/// after 15 minutes without a request and so refills the allowance. Every search
/// costs the most ever measured, and eight run at once.
#[test]
fn no_pattern_of_restarts_gets_more_than_the_monthly_number() {
    const MONTHLY: u64 = 8_000_000;
    const DEAREST: u64 = 300;
    let greedy = |awake: Duration| {
        let start = Instant::now();
        let (mut spent, mut now) = (0, start);
        while now < start + LONGEST_MONTH {
            let mut allowance = Allowance::new(MONTHLY, now);
            let asleep = now + awake;
            loop {
                let mut running = 0;
                while let Some(next) = (running < 8).then(|| allowance.reserve(now).ok()).flatten() {
                    (allowance, running) = (next, running + 1);
                }
                for _ in 0..running {
                    allowance = allowance.settle(DEAREST, now);
                }
                spent += running * DEAREST;
                match allowance.reserve(now) {
                    Err(wait) if now + wait <= asleep => now += wait,
                    _ => break,
                }
            }
            now = asleep + 15 * MINUTE;
        }
        spent
    };
    // Awake for a moment, for a while, and all month.
    for awake in [Duration::ZERO, MINUTE, 10 * MINUTE, 60 * MINUTE, LONGEST_MONTH] {
        let spent = greedy(awake);
        assert!(spent <= MONTHLY + 8 * DEAREST, "{spent} when awake for {awake:?}");
        assert!(spent > MONTHLY / 2, "the test spends too little to mean anything: {spent} for {awake:?}");
    }
}

#[test]
fn the_monthly_number_is_a_setting() {
    let parse = |value: &'static str| {
        Config::parse(move |name| (name == "COLDSEEK_STORAGE_READS_PER_MONTH").then(|| value.to_owned()))
            .map(|config| config.limits.storage_reads_per_month)
    };
    assert_eq!(parse("").unwrap(), 8_000_000);
    assert_eq!(parse("5000000").unwrap(), 5_000_000);
    // Less would refuse every search, which looks like a broken server.
    let too_small = MIN_READS_PER_MONTH - 1;
    let error = Config::parse(|name| (name == "COLDSEEK_STORAGE_READS_PER_MONTH").then(|| too_small.to_string()));
    assert!(error.unwrap_err().to_string().contains(&MIN_READS_PER_MONTH.to_string()));
    assert!(parse("lots").is_err());
}

/// The real engine over a counting store. If its trace and the meter disagree,
/// the budget is charging the wrong number.
#[tokio::test]
async fn the_trace_and_the_meter_agree_on_the_real_engine() {
    let reads = Counter::default();
    let store = Arc::new(MeteredStore::new(Arc::new(InMemory::new()), reads.clone()));
    let engine = || Engine::new(store.clone(), EngineConfig { dim: 4, ..EngineConfig::default() });
    let ns = Namespace::new("arxiv").unwrap();
    let doc = |i: u32| Document {
        id: format!("doc-{i}"),
        title: format!("word{i}"),
        text: "shared words".into(),
        attrs: Attrs::new(),
        vector: vec![1.0, i as f32, 0.5, (i % 7) as f32],
    };
    engine().bulk_load(&ns, (0..500).map(doc).collect()).await.unwrap();

    let engine = engine();
    for (what, fresh) in [("first", false), ("repeated", false), ("cache bypassed", true)] {
        let request = SearchRequest {
            mode: Mode::Hybrid,
            text: "word42 shared".into(),
            vector: Some(vec![1.0, 42.0, 0.5, 0.0]),
            k: 10,
            filter: None,
            probes: None,
            fresh,
        };
        let before = reads.get();
        let reply = engine.search(&ns, request).await.unwrap();
        assert_eq!(requests(&reply.trace), reads.get() - before, "{what}");
        assert!(reads.get() - before >= 4, "{what}");
    }
    let before = reads.get();
    engine.stats(&ns).await.unwrap();
    assert_eq!(reads.get() - before, 4);
}
