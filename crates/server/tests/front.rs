//! CORS, metrics, configuration, and a real socket.

mod common;

use std::{
    io::{self, Read},
    time::Duration,
};

use axum::{
    body::to_bytes,
    http::{Method, StatusCode},
};
use coldseek_server::{
    Config,
    serve::{Connections, serve},
};
use common::{App, Behave, app, app_with, request, with_header};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
use tower::ServiceExt;

const PAGE: &str = "https://coldseek.example";
const SEARCH: &str = "/v1/ns/arxiv/search";

fn app_for_page() -> App {
    app_with(Behave::Answer, |config| config.cors_origin = Some(PAGE.parse().unwrap()))
}

#[tokio::test]
async fn without_a_configured_origin_there_are_no_cors_headers() {
    let request = with_header(request(Method::POST, SEARCH, r#"{"query":"q"}"#), "origin", PAGE);
    let reply = app().send(request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("access-control-allow-origin"), None);
}

#[tokio::test]
async fn only_the_configured_origin_is_ever_allowed() {
    let app = app_for_page();
    for origin in [PAGE, "https://evil.example", "null"] {
        let request = with_header(request(Method::POST, SEARCH, r#"{"query":"q"}"#), "origin", origin);
        assert_eq!(app.send(request).await.header("access-control-allow-origin"), Some(PAGE), "{origin}");
    }
}

#[tokio::test]
async fn the_page_can_read_errors_too() {
    let app = app_for_page();
    let bad = with_header(request(Method::POST, SEARCH, "{"), "origin", PAGE);
    let missing = with_header(request(Method::GET, "/nothing", ""), "origin", PAGE);
    for request in [bad, missing] {
        assert_eq!(app.send(request).await.header("access-control-allow-origin"), Some(PAGE));
    }
}

#[tokio::test]
async fn a_preflight_allows_searching_but_not_writing() {
    let mut preflight = with_header(request(Method::OPTIONS, SEARCH, ""), "origin", PAGE);
    preflight.headers_mut().insert("access-control-request-method", "POST".parse().unwrap());
    let reply = app_for_page().send(preflight).await;
    assert_eq!(reply.status, StatusCode::OK);
    let methods = reply.header("access-control-allow-methods").unwrap();
    assert!(methods.contains("POST") && !methods.contains("DELETE"), "{methods}");
    assert_eq!(reply.header("access-control-allow-headers"), Some("content-type"));
    assert_eq!(reply.header("access-control-allow-credentials"), None);
}

/// Bytes sent are what the free plan runs out of first, and browsers accept gzip.
#[tokio::test]
async fn long_replies_are_compressed_for_whoever_accepts_that() {
    let app = app();
    let ask = |request, encodings| app.router.clone().oneshot(with_header(request, "accept-encoding", encodings));
    let search = || request(Method::POST, SEARCH, r#"{"query":"q","mode":"text"}"#);
    let plain = app.send(search()).await;
    assert!(plain.text.len() > 1_000 && plain.header("content-encoding").is_none(), "{}", plain.text.len());
    assert_eq!(plain.header("vary"), Some("accept-encoding"));

    let packed = ask(search(), "br, gzip").await.unwrap();
    assert_eq!(packed.headers()["content-encoding"], "gzip");
    let bytes = to_bytes(packed.into_body(), usize::MAX).await.unwrap();
    let mut text = String::new();
    flate2::read::GzDecoder::new(&bytes[..]).read_to_string(&mut text).unwrap();
    assert!(bytes.len() < text.len() / 2, "{} of {}", bytes.len(), text.len());
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["hits"], plain.json()["hits"]);

    let short = ask(request(Method::GET, "/v1/ns/arxiv/stats", ""), "gzip").await.unwrap();
    assert!(!short.headers().contains_key("content-encoding"), "it would hardly get shorter");
}

#[tokio::test]
async fn metrics_count_requests_searches_and_storage() {
    let app = app();
    app.search(r#"{"query":"q"}"#).await;
    app.search("{").await;
    app.send(request(Method::from_bytes(b"BREW").unwrap(), "/coffee-pot", "")).await;
    let reply = app.admin(Method::GET, "/metrics", "").await;
    assert_eq!(reply.status, StatusCode::OK);
    for line in [
        r#"coldseek_http_requests_total{method="POST",route="/v1/ns/{ns}/search",status="200"} 1"#,
        r#"coldseek_http_requests_total{method="POST",route="/v1/ns/{ns}/search",status="400"} 1"#,
        r#"coldseek_http_requests_total{method="other",route="unmatched",status="404"} 1"#,
        r#"coldseek_search_duration_seconds_count{mode="hybrid",outcome="answered"} 1"#,
        "coldseek_storage_requests_total 7",
        "coldseek_storage_fetched_bytes_total 900",
    ] {
        assert!(reply.text.lines().any(|have| have == line), "missing {line} in\n{}", reply.text);
    }
    assert!(!reply.text.contains("coffee-pot"));
}

#[test]
fn settings_have_the_documented_defaults() {
    let config = Config::parse(|_| None).unwrap();
    assert_eq!((config.port, config.dim, config.cache_bytes), (8080, 256, 128 << 20));
    assert!(config.admin_token.is_none() && config.cors_origin.is_none());
    assert_eq!(config.shown_namespace.as_str(), "arxiv");
}

#[test]
fn bad_settings_stop_the_server_from_starting() {
    let parse = |name: &'static str, value: &'static str| {
        Config::parse(move |asked| (asked == name).then(|| value.to_owned())).map_err(|error| error.to_string())
    };
    for (name, value) in [
        ("PORT", "http"),
        ("PORT", "70000"),
        ("COLDSEEK_DIM", "-1"),
        ("COLDSEEK_CACHE_MB", "lots"),
        ("COLDSEEK_ADMIN_TOKEN", "hunter2"),
        ("COLDSEEK_NAMESPACE", "../x"),
        ("COLDSEEK_CORS_ORIGIN", "*"),
        ("COLDSEEK_CORS_ORIGIN", "coldseek.example"),
        ("COLDSEEK_CORS_ORIGIN", "https://coldseek.example/"),
        ("COLDSEEK_CORS_ORIGIN", "https://a.example, https://b.example"),
    ] {
        let error = parse(name, value).unwrap_err();
        assert!(error.contains(name), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
    // An unset secret in a hosting dashboard arrives as an empty string.
    assert!(parse("COLDSEEK_ADMIN_TOKEN", "").unwrap().admin_token.is_none());
    assert!(parse("COLDSEEK_CORS_ORIGIN", "http://localhost:3000").unwrap().cors_origin.is_some());
}

struct Running {
    address: std::net::SocketAddr,
    stop: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<io::Result<()>>,
}

async fn run(app: &App, drain: Duration) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let wait = async move {
        let _ = stopped.await;
    };
    Running {
        address,
        stop,
        server: tokio::spawn(serve(listener, app.router.clone(), wait, drain, Connections::default())),
    }
}

async fn talk(address: std::net::SocketAddr) -> String {
    let body = json!({"query": "q", "mode": "text"}).to_string();
    let mut socket = TcpStream::connect(address).await.unwrap();
    let head = "Host: x\r\nContent-Type: application/json\r\nConnection: close";
    let message = format!("POST {SEARCH} HTTP/1.1\r\n{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
    socket.write_all(message.as_bytes()).await.unwrap();
    let mut reply = String::new();
    let _ = socket.read_to_string(&mut reply).await;
    reply
}

#[tokio::test]
async fn shutdown_lets_a_running_search_finish() {
    let app = app_with(Behave::Take(Duration::from_millis(300)), |_| {});
    let running = run(&app, Duration::from_secs(10)).await;
    let client = tokio::spawn(talk(running.address));
    while app.engine.searches.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    running.stop.send(()).unwrap();
    let reply = client.await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 200") && reply.contains("2401.00001"), "{reply}");
    running.server.await.unwrap().unwrap();
    assert!(TcpStream::connect(running.address).await.is_err());
}

#[tokio::test]
async fn shutdown_does_not_wait_for_ever() {
    let app = app_with(Behave::Take(Duration::from_secs(3600)), |_| {});
    let running = run(&app, Duration::from_millis(100)).await;
    let _client = tokio::spawn(talk(running.address));
    while app.engine.searches.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    running.stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), running.server).await.unwrap().unwrap().unwrap();
}
