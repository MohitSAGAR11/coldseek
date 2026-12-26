//! Authentication and the write routes.

mod common;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    http::{Method, StatusCode},
};
use coldseek_core::Error;
use common::{BEARER, Behave, TOKEN, app, app_with, config, request, with_header};
use serde_json::{Value, json};

const DOCUMENTS: &str = "/v1/ns/arxiv/documents";
const WRITES: [(Method, &str); 3] =
    [(Method::POST, DOCUMENTS), (Method::DELETE, DOCUMENTS), (Method::POST, "/v1/admin/cache/drop")];

fn paper(id: &str) -> Value {
    json!({"id": id, "title": "Cold storage", "text": "An abstract.", "attrs": {"year": 2024}})
}

fn batch(papers: &[Value]) -> String {
    json!({ "documents": papers }).to_string()
}

#[tokio::test]
async fn writes_are_forbidden_when_no_token_is_configured() {
    let app = app_with(Behave::Answer, |config| config.admin_token = None);
    for (method, path) in WRITES {
        for authorization in [BEARER, "Bearer ", "Bearer"] {
            let request = with_header(request(method.clone(), path, "{}"), "authorization", authorization);
            let reply = app.send(request).await;
            assert_eq!((reply.status, reply.code().as_str()), (StatusCode::FORBIDDEN, "writes_disabled"), "{path}");
        }
    }
}

#[tokio::test]
async fn a_missing_or_wrong_token_is_unauthorized() {
    let app = app();
    let wrong = [
        "",
        "Bearer",
        "Bearer ",
        "Bearer wrong",
        "Bearer correct-horse-battery-stapl",
        "Bearer correct-horse-battery-staplf",
        "Bearer correct-horse-battery-staple2",
        "Basic correct-horse-battery-staple",
        TOKEN,
    ];
    for (method, path) in WRITES {
        let anonymous = app.send(request(method.clone(), path, "{}")).await;
        assert_eq!((anonymous.status, anonymous.code().as_str()), (StatusCode::UNAUTHORIZED, "unauthorized"));
        assert_eq!(anonymous.header("www-authenticate"), Some("Bearer"));
        for authorization in wrong {
            let request = with_header(request(method.clone(), path, "{}"), "authorization", authorization);
            assert_eq!(app.send(request).await.status, StatusCode::UNAUTHORIZED, "{authorization:?}");
        }
    }
    assert_eq!(app.engine.cache_drops.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_anonymous_upload_is_refused_without_reading_it() {
    let read = Arc::new(AtomicBool::new(false));
    let seen = read.clone();
    let body = Body::from_stream(tokio_stream::iter(std::iter::from_fn(move || {
        seen.store(true, Ordering::SeqCst);
        Some(Ok::<_, std::io::Error>(Bytes::from_static(&[b' '; 1024])))
    })));
    let reply = app().send(request(Method::POST, DOCUMENTS, body)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(!read.load(Ordering::SeqCst));
}

#[test]
fn the_token_cannot_be_printed_by_accident() {
    let shown = format!("{:?}", config());
    assert!(shown.contains("hidden") && !shown.contains(TOKEN), "{shown}");
}

#[tokio::test]
async fn documents_are_embedded_from_title_and_text() {
    let app = app();
    let reply = app.admin(Method::POST, DOCUMENTS, batch(&[paper("a"), paper("b")])).await;
    assert_eq!((reply.status, reply.json()), (StatusCode::OK, json!({"seq": 7})));
    assert_eq!(*app.embedder.seen.lock().unwrap(), ["Cold storage\nAn abstract."; 2]);
    let upserts = app.engine.upserts.lock().unwrap();
    assert_eq!(upserts[0].iter().map(|doc| doc.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    assert_eq!(upserts[0][0].vector, [1.0, 0.0, 0.0, 0.0]);
}

#[tokio::test]
async fn a_supplied_vector_is_normalized_and_used() {
    let app = app();
    let mut with_vector = paper("a");
    with_vector["vector"] = json!([0.0, 3.0, 0.0, 4.0]);
    let reply = app.admin(Method::POST, DOCUMENTS, batch(&[with_vector, paper("b")])).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(app.embedder.seen.lock().unwrap().len(), 1);
    let upserts = app.engine.upserts.lock().unwrap();
    assert_eq!(upserts[0][0].vector, [0.0, 0.6, 0.0, 0.8]);
    assert_eq!(upserts[0][1].vector, [1.0, 0.0, 0.0, 0.0]);
}

#[tokio::test]
async fn unusable_documents_are_rejected_before_the_engine() {
    let app = app();
    let with = |key: &str, value: Value| {
        let mut paper = paper("a");
        paper[key] = value;
        batch(&[paper])
    };
    let cases = [
        batch(&[]),
        batch(&vec![paper("a"); 2]),
        batch(&(0..1001).map(|i| paper(&i.to_string())).collect::<Vec<_>>()),
        with("id", json!("")),
        with("id", json!("x".repeat(257))),
        with("title", json!("x".repeat(5_000))),
        with("text", json!("x".repeat(70_000))),
        with("title", json!("zzz")),
        with("vector", json!([1.0, 0.0])),
        with("vector", json!([0.0, 0.0, 0.0, 0.0])),
        with("vector", json!(["a"])),
        with("attrs", json!({"nested": {"no": 1}})),
        with("extra", json!(1)),
        json!({"documents": [{"id": "a"}]}).to_string(),
        "{".into(),
    ];
    for case in cases {
        let reply = app.admin(Method::POST, DOCUMENTS, case.clone()).await;
        let shown = &case[..case.len().min(120)];
        assert_eq!((reply.status, reply.code().as_str()), (StatusCode::BAD_REQUEST, "invalid_input"), "{shown}");
    }
    assert!(app.engine.upserts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn uploads_may_be_larger_than_searches_but_not_unbounded() {
    let app = app();
    let mut long = paper("a");
    long["text"] = json!("x".repeat(60_000));
    assert_eq!(app.admin(Method::POST, DOCUMENTS, batch(&[long])).await.status, StatusCode::OK);
    let reply = app.admin(Method::POST, DOCUMENTS, vec![b' '; (4 << 20) + 1]).await;
    assert_eq!((reply.status, reply.code().as_str()), (StatusCode::PAYLOAD_TOO_LARGE, "too_large"));
}

#[tokio::test]
async fn deletes_pass_the_ids_on() {
    let app = app();
    let reply = app.admin(Method::DELETE, DOCUMENTS, json!({"ids": ["a", "b"]}).to_string()).await;
    assert_eq!((reply.status, reply.json()), (StatusCode::OK, json!({"seq": 8})));
    assert_eq!(*app.engine.deletes.lock().unwrap(), [["a", "b"]]);
    for bad in [json!({"ids": []}), json!({"ids": [""]}), json!({"ids": ["x".repeat(257)]}), json!({"id": "a"})] {
        let reply = app.admin(Method::DELETE, DOCUMENTS, bad.to_string()).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn dropping_the_cache_returns_no_content() {
    let app = app();
    let reply = app.admin(Method::POST, "/v1/admin/cache/drop", "").await;
    assert_eq!((reply.status, reply.text.as_str()), (StatusCode::NO_CONTENT, ""));
    assert_eq!(app.engine.cache_drops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_write_with_an_unknown_outcome_says_so() {
    for behave in [Behave::Fail(|| Error::Uncertain(common::SECRET.into())), Behave::Panic] {
        let app = app_with(behave, |_| {});
        for (method, body) in
            [(Method::POST, batch(&[paper("a")])), (Method::DELETE, json!({"ids": ["a"]}).to_string())]
        {
            let reply = app.admin(method, DOCUMENTS, body).await;
            assert_eq!((reply.status, reply.code().as_str()), (StatusCode::SERVICE_UNAVAILABLE, "uncertain"));
            assert!(reply.text.contains("may or may not have been saved"), "{}", reply.text);
            assert!(!reply.text.contains("manifest"), "{}", reply.text);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_write_that_times_out_is_uncertain_and_still_finishes() {
    let app = app_with(Behave::Take(Duration::from_secs(90)), |_| {});
    let mut with_vector = paper("a");
    with_vector["vector"] = json!([1.0, 0.0, 0.0, 0.0]);
    let reply = app.admin(Method::POST, DOCUMENTS, batch(&[with_vector])).await;
    assert_eq!((reply.status, reply.code().as_str()), (StatusCode::SERVICE_UNAVAILABLE, "uncertain"));
    assert!(app.engine.upserts.lock().unwrap().is_empty());
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(app.engine.upserts.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_client_that_disconnects_does_not_cancel_its_write() {
    let app = app_with(Behave::Take(Duration::from_secs(5)), |_| {});
    let write = app.admin(Method::DELETE, DOCUMENTS, json!({"ids": ["a"]}).to_string());
    assert!(tokio::time::timeout(Duration::from_secs(1), write).await.is_err());
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(app.engine.deletes.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn writes_over_the_cap_are_shed_and_never_start() {
    let app = app_with(Behave::Take(Duration::from_secs(5)), |config| config.limits.concurrent_writes = 1);
    let body = || json!({"ids": ["a"]}).to_string();
    let (first, second) =
        tokio::join!(app.admin(Method::DELETE, DOCUMENTS, body()), app.admin(Method::DELETE, DOCUMENTS, body()));
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!((second.status, second.code().as_str()), (StatusCode::SERVICE_UNAVAILABLE, "overloaded"));
    assert_eq!(app.engine.deletes.lock().unwrap().len(), 1);
}
