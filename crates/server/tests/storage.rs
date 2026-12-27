//! What the server notices about its object storage, over a real S3 client.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use axum::{Router, http::StatusCode, response::IntoResponse, routing::get};
use coldseek_server::meter::{Meter, MeteredStore};
use object_store::{ClientOptions, ObjectStore, ObjectStoreExt, RetryConfig, aws::AmazonS3Builder, path::Path};
use prometheus_client::metrics::counter::Counter;
use tokio::net::TcpListener;

/// S3 that answers everything with one status, and how often it was asked.
struct Stub {
    status: Arc<Mutex<StatusCode>>,
    asked: Arc<AtomicUsize>,
    now: Arc<Mutex<SystemTime>>,
    meter: Meter,
    store: MeteredStore,
}

async fn stub(status: u16) -> Stub {
    let status = Arc::new(Mutex::new(StatusCode::from_u16(status).unwrap()));
    let asked = Arc::new(AtomicUsize::new(0));
    let answer = {
        let (status, asked) = (status.clone(), asked.clone());
        move || {
            asked.fetch_add(1, Ordering::SeqCst);
            let headers = [("etag", "\"1\""), ("last-modified", "Sat, 26 Dec 2026 00:00:00 GMT"), ("retry-after", "7")];
            std::future::ready((*status.lock().unwrap(), headers, "0123456789").into_response())
        }
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().fallback(get(answer.clone()).put(answer));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let s3 = AmazonS3Builder::new()
        .with_endpoint(endpoint)
        .with_bucket_name("coldseek")
        .with_region("auto")
        .with_access_key_id("key")
        .with_secret_access_key("secret")
        .with_client_options(ClientOptions::new().with_allow_http(true))
        .with_retry(RetryConfig { max_retries: 0, ..RetryConfig::default() })
        .build()
        .unwrap();
    let now = Arc::new(Mutex::new(SystemTime::now()));
    let clock = {
        let now = now.clone();
        Arc::new(move || *now.lock().unwrap())
    };
    let meter = Meter::new(Counter::default(), Counter::default(), clock);
    let store = MeteredStore::new(Arc::new(s3), meter.clone());
    Stub { status, asked, now, meter, store }
}

#[tokio::test]
async fn reads_and_their_bytes_are_counted() {
    let s3 = stub(200).await;
    s3.store.get(&Path::from("a")).await.unwrap();
    s3.store.get(&Path::from("b")).await.unwrap();
    assert_eq!((s3.meter.reads.get(), s3.meter.fetched.get()), (2, 20));
    assert_eq!(s3.meter.pause(), None);
}

/// The engine tries a failed read again within milliseconds. That must not reach
/// storage that has just asked to be left alone.
#[tokio::test]
async fn storage_that_is_overloaded_is_left_alone_for_a_while() {
    for (status, pause) in [(429, 60), (503, 10)] {
        let s3 = stub(status).await;
        assert!(s3.store.get(&Path::from("a")).await.is_err());
        assert_eq!(s3.meter.pause(), Some(Duration::from_secs(pause)), "{status}");
        for _ in 0..20 {
            assert!(s3.store.get(&Path::from("a")).await.is_err());
        }
        assert_eq!((s3.asked.load(Ordering::SeqCst), s3.meter.reads.get()), (1, 1), "{status}");

        *s3.status.lock().unwrap() = StatusCode::OK;
        *s3.now.lock().unwrap() += Duration::from_secs(pause);
        assert_eq!(s3.meter.pause(), None);
        assert!(s3.store.get(&Path::from("a")).await.is_ok(), "{status}");
    }
}

#[tokio::test]
async fn a_refused_write_starts_a_pause_too() {
    let s3 = stub(429).await;
    assert!(s3.store.put(&Path::from("a"), "x".into()).await.is_err());
    assert!(s3.meter.pause().is_some());
}

#[tokio::test]
async fn other_failures_are_not_a_reason_to_wait() {
    for status in [404, 403, 500] {
        let s3 = stub(status).await;
        assert!(s3.store.get(&Path::from("a")).await.is_err());
        assert_eq!(s3.meter.pause(), None, "{status}");
    }
}
