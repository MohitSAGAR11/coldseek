//! The MCP endpoint, spoken to as a client would over plain HTTP.

mod common;

use axum::http::{Method, StatusCode};
use coldseek_core::{AttrValue, Error, Filter};
use coldseek_server::rate_limit::Rate;
use common::{App, Behave, Reply, SECRET, app, app_with, long_text, request, with_header};
use serde_json::{Value, json};

async fn post(app: &App, body: String) -> Reply {
    let request = with_header(request(Method::POST, "/mcp", body), "accept", "application/json, text/event-stream");
    app.send(with_header(request, "host", "coldseek.onrender.com")).await
}

async fn rpc(app: &App, method: &str, params: Value) -> Value {
    let reply = post(app, json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    reply.json()
}

async fn call(app: &App, arguments: Value) -> Value {
    rpc(app, "tools/call", json!({"name": "search_papers", "arguments": arguments})).await
}

#[tokio::test]
async fn a_client_can_initialize_without_a_session() {
    let params = json!({"protocolVersion": "2025-06-18", "capabilities": {},
                        "clientInfo": {"name": "test", "version": "1"}});
    let reply = rpc(&app(), "initialize", params).await;
    assert_eq!(reply["result"]["serverInfo"]["name"], "coldseek");
    assert!(reply["result"]["capabilities"]["tools"].is_object(), "{reply}");
}

/// Clients on the 2026-07-28 protocol never initialize. Each request names its
/// version in a header and in its metadata.
#[tokio::test]
async fn a_client_on_the_sessionless_protocol_can_search() {
    let version = "2026-07-28";
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "search_papers", "arguments": {"query": "cold storage"},
        "_meta": {"io.modelcontextprotocol/protocolVersion": version,
                  "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
                  "io.modelcontextprotocol/clientCapabilities": {}}}});
    let mut request = request(Method::POST, "/mcp", body.to_string());
    for (name, value) in [
        ("accept", "application/json, text/event-stream"),
        ("host", "coldseek.onrender.com"),
        ("mcp-protocol-version", version),
        ("mcp-method", "tools/call"),
        ("mcp-name", "search_papers"),
    ] {
        request = with_header(request, name, value);
    }
    let reply = app().send(request).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(reply.json()["result"]["structuredContent"]["papers"][0]["id"], "2401.00001", "{}", reply.text);
}

#[tokio::test]
async fn there_is_exactly_one_tool_and_it_is_read_only() {
    let reply = rpc(&app(), "tools/list", json!({})).await;
    let tools = reply["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "search_papers");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    let inputs: Vec<_> = tools[0]["inputSchema"]["properties"].as_object().unwrap().keys().collect();
    assert_eq!(inputs, ["category", "k", "query", "year_from", "year_to"]);
    assert_eq!(tools[0]["inputSchema"]["required"], json!(["query"]));
}

#[tokio::test]
async fn the_tool_returns_papers_with_links() {
    let app = app();
    let reply = call(&app, json!({"query": "cold storage"})).await;
    assert_eq!(reply["result"]["isError"], false);
    let paper = &reply["result"]["structuredContent"]["papers"][0];
    let expected = json!({"id": "2401.00001", "url": "https://arxiv.org/abs/2401.00001", "title": "Cold storage",
        "abstract": long_text(), "year": 2024, "categories": ["cs.DB"], "score": 0.5});
    assert_eq!(*paper, expected);
    let searches = app.engine.searches.lock().unwrap();
    assert_eq!((searches[0].0.as_str(), searches[0].1.k), ("arxiv", 5));
    assert!(searches[0].1.filter.is_none() && !searches[0].1.fresh);
}

#[tokio::test]
async fn years_and_category_become_a_filter() {
    let app = app();
    call(&app, json!({"query": "q", "k": 20, "year_from": 2020, "year_to": 2022, "category": "cs.DB"})).await;
    call(&app, json!({"query": "q", "year_from": 2023})).await;
    let searches = app.engine.searches.lock().unwrap();
    let range = |gte, lte| Filter::Range { attr: "year".into(), gte, lte };
    let category = Filter::Eq { attr: "categories".into(), value: AttrValue::Str("cs.DB".into()) };
    assert_eq!(searches[0].1.filter, Some(Filter::And(vec![range(Some(2020), Some(2022)), category])));
    assert_eq!(searches[1].1.filter, Some(Filter::And(vec![range(Some(2023), None)])));
}

#[tokio::test]
async fn bad_arguments_are_explained_to_the_model() {
    let app = app();
    for arguments in [json!({"query": ""}), json!({"query": "q", "k": 21}), json!({"query": "x".repeat(513)})] {
        let reply = call(&app, arguments).await;
        assert_eq!(reply["result"]["isError"], true, "{reply}");
    }
    for arguments in [json!({}), json!({"query": 5}), json!({"query": "q", "fresh": true})] {
        let reply = call(&app, arguments).await;
        assert!(reply["error"].is_object() || reply["result"]["isError"] == true, "{reply}");
    }
    assert!(app.engine.searches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn engine_failures_stay_private() {
    for behave in [Behave::Fail(|| Error::Corrupt(SECRET.into())), Behave::Fail(|| Error::NotFound(SECRET.into()))] {
        let reply = call(&app_with(behave, |_| {}), json!({"query": "q"})).await;
        assert_eq!(reply["result"]["isError"], true);
        assert!(!reply.to_string().contains("manifest"), "{reply}");
    }
}

#[tokio::test]
async fn the_tool_and_the_search_route_share_one_allowance() {
    let app = app_with(Behave::Answer, |config| config.limits.rates.search = Rate { burst: 2, per_minute: 1 });
    assert_eq!(app.search(r#"{"query":"q"}"#).await.status, StatusCode::OK);
    assert_eq!(call(&app, json!({"query": "q"})).await["result"]["isError"], false);
    let refused = call(&app, json!({"query": "q"})).await;
    assert_eq!(refused["result"]["isError"], true);
    assert!(refused.to_string().contains("too many requests"), "{refused}");
    assert_eq!(app.search(r#"{"query":"q"}"#).await.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn the_tool_and_the_search_route_share_one_concurrency_cap() {
    let app = app_with(Behave::Answer, |config| config.limits.concurrent_searches = 0);
    let reply = call(&app, json!({"query": "q"})).await;
    assert_eq!(reply["result"]["isError"], true);
    assert!(reply.to_string().contains("busy"), "{reply}");
}

#[tokio::test]
async fn hostile_messages_are_refused() {
    let app = app();
    for body in ["", "{", "[]", "null", r#"{"jsonrpc":"2.0"}"#, &"[".repeat(10_000)] {
        let status = post(&app, body.to_owned()).await.status;
        assert!(status.is_client_error(), "{:?} gave {status}", &body[..body.len().min(20)]);
    }
    let big = json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": {"pad": "x".repeat(20_000)}});
    assert_eq!(post(&app, big.to_string()).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(app.send(request(Method::GET, "/mcp", "")).await.status, StatusCode::METHOD_NOT_ALLOWED);
}
