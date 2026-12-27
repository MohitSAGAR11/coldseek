//! What someone without the admin token may ask for.

mod common;

use std::time::Duration;

use axum::http::{Method, Request, StatusCode};
use common::{App, BEARER, Behave, Reply, TRACED, app, app_with, from_visitor, request, with_header};
use serde_json::{Value, json};

const SEARCH: &str = "/v1/ns/arxiv/search";
const ELSEWHERE: &str = "/v1/ns/private-notes/search";

fn as_owner(request: Request<axum::body::Body>) -> Request<axum::body::Body> {
    with_header(request, "authorization", BEARER)
}

fn asking(path: &str, body: &Value) -> Request<axum::body::Body> {
    request(Method::POST, path, body.to_string())
}

/// A filter with `leaves` conditions in one `and`.
fn conditions(leaves: usize) -> Value {
    let leaf = json!({"range": {"attr": "year", "gte": 1995, "lte": 2020}});
    json!({"and": vec![leaf; leaves]})
}

/// Without the token. It is needed for the metrics themselves.
async fn metric(app: &App, name: &str) -> u64 {
    let text = app.admin(Method::GET, "/metrics", "").await.text;
    let line = text.lines().find_map(|line| line.strip_prefix(name).map(str::to_owned));
    line.unwrap_or_else(|| panic!("no {name} in {text}")).trim().parse().unwrap()
}

#[tokio::test]
async fn guests_get_20_results_at_most_and_the_owner_100() {
    let app = app();
    let ask = |k: usize| json!({"query": "q", "k": k});
    assert_eq!(app.send(asking(SEARCH, &ask(20))).await.status, StatusCode::OK);
    let refused = app.send(asking(SEARCH, &ask(21))).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(refused.text.contains("1..=20"), "{}", refused.text);
    assert_eq!(app.send(as_owner(asking(SEARCH, &ask(100)))).await.status, StatusCode::OK);
    assert_eq!(app.send(as_owner(asking(SEARCH, &ask(101)))).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn guests_get_smaller_filters_than_the_owner() {
    let app = app();
    let ask = |filter: Value| json!({"query": "q", "filter": filter});
    assert_eq!(app.send(asking(SEARCH, &ask(conditions(31)))).await.status, StatusCode::OK);
    // Each value of a list has to be looked up, so it counts as a condition.
    let list = json!({"in": {"attr": "categories", "values": vec!["cs.LG"; 33]}});
    for filter in [conditions(32), list] {
        let reply = app.send(asking(SEARCH, &ask(filter.clone()))).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{filter}");
        assert!(reply.text.contains("32"), "{}", reply.text);
        assert_eq!(app.send(as_owner(asking(SEARCH, &ask(filter)))).await.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn guests_see_no_namespace_but_the_one_on_show() {
    let app = app();
    let stats = || request(Method::GET, "/v1/ns/private-notes/stats", "");
    let search = || asking(ELSEWHERE, &json!({"query": "launch notes"}));
    for refused in [app.send(search()).await, app.send(stats()).await] {
        assert_eq!((refused.status, refused.code().as_str()), (StatusCode::NOT_FOUND, "not_found"));
    }
    // Not even asked, so nothing was read and nothing can leak through timing.
    assert!(app.engine.searches.lock().unwrap().is_empty() && app.engine.opened.lock().unwrap().is_empty());

    for allowed in [app.send(as_owner(search())).await, app.send(as_owner(stats())).await] {
        assert_eq!(allowed.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn a_wrong_token_is_an_error_and_not_a_guest() {
    let app = app();
    for path in [SEARCH, ELSEWHERE] {
        let guess = with_header(asking(path, &json!({"query": "q"})), "authorization", "Bearer guess");
        assert_eq!(app.send(guess).await.status, StatusCode::UNAUTHORIZED);
    }
    assert!(app.engine.searches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_the_owner_sees_the_metrics() {
    let app = app();
    assert_eq!(app.send(request(Method::GET, "/metrics", "")).await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(app.send(as_owner(request(Method::GET, "/metrics", ""))).await.status, StatusCode::OK);
}

/// Hanging up must not hide what a search costs, nor free its place for another
/// while the engine is still at work on it.
#[tokio::test]
async fn an_abandoned_search_runs_to_its_end_and_is_counted() {
    let app = app_with(Behave::Take(Duration::from_millis(300)), |config| config.limits.concurrent_searches = 1);
    let search = |visitor| from_visitor(visitor, Method::POST, SEARCH, json!({"query": "q"}).to_string());
    let hung_up = tokio::time::timeout(Duration::from_millis(50), app.send(search("203.0.113.1"))).await;
    assert!(hung_up.is_err());

    let next: Reply = app.send(search("203.0.113.2")).await;
    assert_eq!(next.code(), "overloaded");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(metric(&app, "coldseek_storage_requests_total ").await, u64::from(TRACED));
    assert_eq!(app.send(search("203.0.113.2")).await.status, StatusCode::OK);
}
