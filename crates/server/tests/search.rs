//! The search route: shape, validation, hostile input, limits, failures.

mod common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Method, StatusCode},
};
use coldseek_core::{AttrValue, Error, Filter, service::Mode};
use common::{Behave, SECRET, app, app_with, request, starting_app, with_header};
use serde_json::json;

#[tokio::test]
async fn a_search_returns_hits_trace_and_embedding_time() {
    let app = app();
    let reply = app.search(json!({"query": "cold storage"}).to_string()).await;
    assert_eq!(reply.status, StatusCode::OK);
    let body = reply.json();
    assert_eq!(body["hits"][0]["id"], "2401.00001");
    assert_eq!(body["hits"][0]["attrs"]["year"], 2024);
    assert_eq!(body["trace"]["round_trips"], 1);
    assert!(body["embed_us"].is_u64());
    assert_eq!(body.as_object().unwrap().len(), 3, "{body}");
}

#[tokio::test]
async fn defaults_follow_the_contract() {
    let app = app();
    app.search(json!({"query": "cold storage"}).to_string()).await;
    let searches = app.engine.searches.lock().unwrap();
    let (ns, request) = &searches[0];
    assert_eq!(ns.as_str(), "arxiv");
    assert_eq!((request.mode, request.k, request.probes, request.fresh), (Mode::Hybrid, 10, None, false));
    assert_eq!(request.text, "cold storage");
    assert!(request.vector.is_some() && request.filter.is_none());
}

#[tokio::test]
async fn every_option_reaches_the_engine() {
    let app = app();
    let filter = json!({"eq": {"attr": "categories", "value": "cs.DB"}});
    let body = json!({"query": "q", "mode": "vector", "k": 20, "filter": filter, "probes": 128, "fresh": true});
    assert_eq!(app.search(body.to_string()).await.status, StatusCode::OK);
    let searches = app.engine.searches.lock().unwrap();
    let request = &searches[0].1;
    assert_eq!((request.mode, request.k, request.probes, request.fresh), (Mode::Vector, 20, Some(128), true));
    let expected = Filter::Eq { attr: "categories".into(), value: AttrValue::Str("cs.DB".into()) };
    assert_eq!(request.filter, Some(expected));
}

#[tokio::test]
async fn text_mode_does_not_run_the_model() {
    let app = app();
    let reply = app.search(json!({"query": "zzz", "mode": "text"}).to_string()).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(app.embedder.seen.lock().unwrap().is_empty());
    assert!(app.engine.searches.lock().unwrap()[0].1.vector.is_none());
}

#[tokio::test]
async fn values_outside_the_limits_are_rejected_before_the_engine() {
    let app = app();
    let eq = json!({"eq": {"attr": "year", "value": 1}});
    let wide: Vec<_> = (0..200).map(|_| eq.clone()).collect();
    let cases = [
        json!({"query": ""}),
        json!({"query": " \n\t "}),
        json!({"query": "x".repeat(513)}),
        json!({"query": "zzz no such words"}),
        json!({"query": "q", "k": 0}),
        json!({"query": "q", "probes": 0}),
        json!({"query": "q", "probes": 129}),
        json!({"query": "q", "filter": {"or": wide}}),
    ];
    for case in cases {
        let reply = app.search(case.to_string()).await;
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::BAD_REQUEST, "invalid_input"), "{case}");
    }
    assert!(app.engine.searches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_query_limit_counts_characters_and_not_bytes() {
    let reply = app().search(json!({"query": "\u{e9}".repeat(512)}).to_string()).await;
    assert_eq!(reply.status, StatusCode::OK);
}

fn nested_filter(depth: usize) -> String {
    let leaf = r#"{"eq":{"attr":"a","value":1}}"#;
    format!(r#"{{"query":"q","filter":{}{leaf}{}}}"#, r#"{"not":"#.repeat(depth), "}".repeat(depth))
}

#[tokio::test]
async fn hostile_json_is_a_400_and_never_a_crash() {
    let app = app();
    let cases: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b"{".to_vec(),
        b"null".to_vec(),
        b"[]".to_vec(),
        b"{\"query\":\"q\"} trailing".to_vec(),
        b"{\"query\":\"\xff\xfe\"}".to_vec(),
        br#"{"query":"q","query":"again"}"#.to_vec(),
        br#"{"query":["q"]}"#.to_vec(),
        br#"{"query":"q","k":-1}"#.to_vec(),
        br#"{"query":"q","k":1.5}"#.to_vec(),
        br#"{"query":"q","k":99999999999999999999999999}"#.to_vec(),
        br#"{"query":"q","mode":"sql"}"#.to_vec(),
        br#"{"query":"q","colour":"red"}"#.to_vec(),
        br#"{"query":"q","filter":{"drop":{}}}"#.to_vec(),
        "[".repeat(15_000).into_bytes(),
        format!(r#"{{"query":{}"#, "[".repeat(15_000)).into_bytes(),
        nested_filter(9).into_bytes(),
        nested_filter(60).into_bytes(),
        nested_filter(1_000).into_bytes(),
    ];
    for case in cases {
        let shown = String::from_utf8_lossy(&case[..case.len().min(60)]).into_owned();
        let reply = app.search(case).await;
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::BAD_REQUEST, "invalid_input"), "{shown}");
    }
    assert!(app.engine.searches.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_error_does_not_echo_unbounded_input() {
    let reply = app().search(json!({"query": "q", ("x".repeat(9_000)): 1}).to_string()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(reply.text.len() < 500, "{} bytes", reply.text.len());
}

#[tokio::test]
async fn large_bodies_are_refused_with_or_without_a_length() {
    let app = app();
    let big = json!({"query": "q", "pad": "x".repeat(20_000)}).to_string();
    let chunks = big.as_bytes().chunks(1000).map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec())).collect::<Vec<_>>();
    let streamed = Body::from_stream(tokio_stream::iter(chunks));
    for reply in [app.search(big).await, app.search(streamed).await] {
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
    }
}

/// Without this, any web page could make its visitors search on our budget.
#[tokio::test]
async fn a_form_or_plain_text_body_is_refused() {
    let app = app();
    for kind in ["text/plain", "application/x-www-form-urlencoded", "", "application/jsonp"] {
        let request = request(Method::POST, "/v1/ns/arxiv/search", r#"{"query":"q"}"#);
        let reply = app.send(with_header(request, "content-type", kind)).await;
        assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{kind:?}");
        assert_eq!(reply.code(), "unsupported_media_type");
    }
    let request = request(Method::POST, "/v1/ns/arxiv/search", r#"{"query":"q"}"#);
    let reply = app.send(with_header(request, "content-type", "Application/JSON; charset=utf-8")).await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn bad_namespaces_routes_and_methods_use_the_error_shape() {
    let app = app();
    for ns in ["ARXIV", "a.b", "..%2fsecrets", "%ff", "a%20b", &"x".repeat(65)] {
        let reply = app.send(request(Method::GET, &format!("/v1/ns/{ns}/stats"), "")).await;
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::BAD_REQUEST, "invalid_input"), "{ns}");
    }
    let missing = app.send(request(Method::GET, "/v1/nothing", "")).await;
    assert_eq!((missing.status, missing.code().as_str()), (StatusCode::NOT_FOUND, "not_found"));
    let wrong = app.send(request(Method::GET, "/v1/ns/arxiv/search", "")).await;
    assert_eq!((wrong.status, wrong.code().as_str()), (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed"));
}

#[tokio::test]
async fn stats_are_returned_as_the_engine_reports_them() {
    let reply = app().send(request(Method::GET, "/v1/ns/arxiv/stats", "")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let expected = json!({"namespace": "arxiv", "documents": 3, "segments": 1, "wal_entries": 0, "epoch": 2, "dim": 4});
    assert_eq!(reply.json(), expected);
}

#[tokio::test]
async fn engine_errors_map_to_status_codes_and_keep_their_details_private() {
    type MakeError = fn() -> Error;
    let cases: [(MakeError, StatusCode, &str); 6] = [
        (|| Error::invalid("k is odd"), StatusCode::BAD_REQUEST, "invalid_input"),
        (|| Error::NotFound(SECRET.into()), StatusCode::NOT_FOUND, "not_found"),
        (|| Error::Conflict(SECRET.into()), StatusCode::CONFLICT, "conflict"),
        (|| Error::Uncertain(SECRET.into()), StatusCode::SERVICE_UNAVAILABLE, "uncertain"),
        (|| Error::Corrupt(SECRET.into()), StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        (|| Error::storage(std::io::Error::other(SECRET)), StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    ];
    for (error, status, code) in cases {
        let app = app_with(Behave::Fail(error), |_| {});
        let search = app.search(json!({"query": "q"}).to_string()).await;
        let stats = app.send(request(Method::GET, "/v1/ns/arxiv/stats", "")).await;
        for reply in [search, stats] {
            assert_eq!((reply.status, reply.code().as_str()), (status, code));
            assert!(!reply.text.contains("manifest") && !reply.text.contains("internal.example"), "{}", reply.text);
        }
    }
}

#[tokio::test]
async fn a_panic_is_a_generic_500() {
    let reply = app_with(Behave::Panic, |_| {}).search(json!({"query": "q"}).to_string()).await;
    assert_eq!((reply.status, reply.code().as_str()), (StatusCode::INTERNAL_SERVER_ERROR, "internal"));
    assert!(!reply.text.contains("manifest"), "{}", reply.text);
}

#[tokio::test(start_paused = true)]
async fn a_slow_search_times_out_and_gives_its_slot_back_when_it_ends() {
    let app = app_with(Behave::Take(Duration::from_secs(40)), |config| config.limits.concurrent_searches = 1);
    let search = || app.search(json!({"query": "q", "mode": "text"}).to_string());
    for _ in 0..3 {
        let reply = search().await;
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::GATEWAY_TIMEOUT, "timeout"));
        assert_eq!(search().await.code(), "overloaded", "it is still running");
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_body_that_never_arrives_times_out() {
    let reply = app().search(Body::from_stream(tokio_stream::pending::<std::io::Result<Vec<u8>>>())).await;
    assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn searches_over_the_cap_are_shed_at_once() {
    let app = app_with(Behave::Take(Duration::from_secs(2)), |config| config.limits.concurrent_searches = 2);
    let body = || json!({"query": "q", "mode": "text"}).to_string();
    let (a, b, c) = tokio::join!(app.search(body()), app.search(body()), app.search(body()));
    assert_eq!([a.status, b.status], [StatusCode::OK; 2]);
    assert_eq!((c.status, c.code().as_str()), (StatusCode::SERVICE_UNAVAILABLE, "overloaded"));
    assert_eq!(c.header("retry-after"), Some("1"));
    assert_eq!(app.search(body()).await.status, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn a_visitor_who_arrives_during_startup_waits_for_it() {
    let app = starting_app(Behave::Answer, |_| {});
    let health = app.send(request(Method::GET, "/healthz", "")).await;
    assert_eq!((health.status, health.json()), (StatusCode::SERVICE_UNAVAILABLE, json!({"status": "starting"})));

    let ready = async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        app.finish_starting();
    };
    let (reply, ()) = tokio::join!(app.search(json!({"query": "q"}).to_string()), ready);
    assert_eq!(reply.status, StatusCode::OK);
    let health = app.send(request(Method::GET, "/healthz", "")).await;
    assert_eq!((health.status, health.json()), (StatusCode::OK, json!({"status": "ok"})));
}
