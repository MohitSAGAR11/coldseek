//! What one visitor may make the server send. The free plan has a limit on it.

mod common;

use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use coldseek_server::rate_limit::{Rate, SentRate};
use common::{App, BEARER, Behave, VISITOR, app, app_with, from_visitor, mcp_request, request, with_header};
use serde_json::json;

const PAGE: &str = "https://example.github.io";
const ALLOWANCE: u64 = 200_000;
/// More than any reply here.
const ONE_REPLY: u64 = 40_000;

fn ping(id: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "ping"}).to_string()
}

type Case = (&'static str, fn() -> Request<Body>);

/// Replies that cost no search. The first two repeat what they were sent.
fn cheap_requests() -> [Case; 4] {
    [
        ("long id", || mcp_request(VISITOR, ping(&"i".repeat(16_000)))),
        ("long version", || with_header(mcp_request(VISITOR, ping("1")), "mcp-protocol-version", &"v".repeat(31_000))),
        ("list of tools", || {
            mcp_request(VISITOR, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string())
        }),
        ("bad search", || request(Method::POST, "/v1/ns/arxiv/search", format!("{{\"{}\":1}}", "x".repeat(16_000)))),
    ]
}

/// Only the allowance can stop anyone here, not the number of requests.
fn app_with_allowance() -> App {
    app_with(Behave::Answer, |config| {
        config.cors_origin = Some(PAGE.parse().unwrap());
        config.limits.rates.any = Rate { burst: 100_000, per_minute: 100_000 };
        config.limits.rates.sent = SentRate { burst: ALLOWANCE, per_minute: 1 };
    })
}

async fn use_up_allowance(app: &App, what: &str, request: fn() -> Request<Body>) {
    let mut sent = 0;
    for _ in 0..1_000 {
        let reply = app.send(request()).await;
        if reply.status == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(reply.code(), "rate_limited", "{what}");
            assert!(reply.header("retry-after").is_some() && reply.text.len() < 200, "{what}: {}", reply.text);
            assert!(sent <= ALLOWANCE + ONE_REPLY, "{what}: {sent} bytes sent");
            return;
        }
        sent += reply.text.len() as u64;
    }
    panic!("{what}: nobody was refused after {sent} bytes");
}

#[tokio::test]
async fn whatever_a_visitor_asks_for_is_part_of_the_allowance() {
    for (what, request) in cheap_requests() {
        let app = app_with_allowance();
        use_up_allowance(&app, what, request).await;
        let elsewhere = app.send(mcp_request("198.51.100.7", ping("1"))).await;
        assert_eq!(elsewhere.status, StatusCode::OK, "others don't pay for it");
    }
}

/// The platform's health check, the page's wake-up and the owner may share an
/// address with whoever used it up.
#[tokio::test]
async fn an_address_without_allowance_is_not_locked_out_of_everything() {
    let app = app_with_allowance();
    let [(what, request_one), ..] = cheap_requests();
    use_up_allowance(&app, what, request_one).await;

    assert_eq!(app.send(request(Method::GET, "/healthz", "")).await.status, StatusCode::OK);
    let preflight = with_header(request(Method::OPTIONS, "/v1/ns/arxiv/search", ""), "origin", PAGE);
    let preflight = with_header(preflight, "access-control-request-method", "POST");
    assert_eq!(app.send(preflight).await.status, StatusCode::OK);

    let metrics = || request(Method::GET, "/metrics", "");
    assert_eq!(app.send(with_header(metrics(), "authorization", BEARER)).await.status, StatusCode::OK);
    let search = json!({"query": "q"}).to_string();
    assert_eq!(app.admin(Method::POST, "/v1/ns/arxiv/search", search).await.status, StatusCode::OK);
    let guess = with_header(metrics(), "authorization", "Bearer not-the-token-at-all");
    for guest in [metrics(), guess] {
        assert_eq!(app.send(guest).await.status, StatusCode::TOO_MANY_REQUESTS);
    }
}

#[tokio::test]
async fn long_ids_and_headers_are_not_repeated() {
    for (what, request) in cheap_requests().into_iter().take(2) {
        let reply = app().send(request()).await;
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::BAD_REQUEST, "invalid_input"), "{what}");
        assert!(reply.text.len() < 200, "{what}: {}", reply.text);
    }
    let twice = r#"{"jsonrpc":"2.0","id":1,"method":"ping","id":"LONG"}"#.replace("LONG", &"i".repeat(15_000));
    assert!(app().send(mcp_request(VISITOR, twice)).await.text.len() < 400);
    let from_real_clients = [json!(1), json!("0b6c1f0e-3a1c-4d57-9a53-3c0a4c7f9d11"), json!(9_007_199_254_740_991_u64)];
    for id in from_real_clients {
        let body = json!({"jsonrpc": "2.0", "id": id, "method": "ping"}).to_string();
        let reply = app().send(mcp_request(VISITOR, body)).await;
        assert_eq!((reply.status, &reply.json()["id"]), (StatusCode::OK, &id));
    }
}

/// Even a reply that reads nothing from storage is sent.
#[tokio::test]
async fn a_used_up_budget_ends_mcp_as_well() {
    let app = app_with(Behave::Answer, |config| config.limits.per_month.sent = 0);
    let reply = app.send(from_visitor(VISITOR, Method::POST, "/v1/ns/arxiv/search", r#"{"query":"q"}"#)).await;
    assert_eq!(reply.code(), "budget_used_up");
    for method in ["ping", "tools/list", "initialize"] {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method}).to_string();
        let reply = app.send(mcp_request(VISITOR, body)).await;
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::TOO_MANY_REQUESTS, "budget_used_up"));
        assert!(reply.text.len() < 300 && reply.header("retry-after").is_some(), "{}", reply.text);
    }
}
