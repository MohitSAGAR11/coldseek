//! A scripted engine and embedder behind the real router.
#![allow(dead_code)] // Each test file uses a different part.

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{HeaderMap, Method, Request, StatusCode},
};
use coldseek_core::{
    AttrValue, Attrs, Document, Error, Result,
    keys::Namespace,
    service::{
        NamespaceStats, QueryTrace, SearchHit, SearchRequest, SearchResponse, SearchService, StorageRead, WriteAck,
    },
};
use coldseek_server::{AppState, Backend, Config, TextEmbedder, meter::Meter, router, traffic::Traffic};
use object_store::{ObjectStore, memory::InMemory};
use serde_json::Value;
use tower::ServiceExt;

pub const TOKEN: &str = "correct-horse-battery-staple";
pub const BEARER: &str = "Bearer correct-horse-battery-staple";
pub const VISITOR: &str = "203.0.113.5";
/// Stands for anything an error could carry that a client must not see.
pub const SECRET: &str = "ns/arxiv/manifest.json at https://internal.example";
pub const DIM: usize = 4;

/// What the fake engine does when called.
#[derive(Clone, Copy)]
pub enum Behave {
    Answer,
    Fail(fn() -> Error),
    Take(Duration),
    /// Holds its thread for this long, as scoring does.
    Compute(Duration),
    /// Storage has had enough, and asks for a minute without requests.
    Throttled,
    Panic,
}

/// What the fake engine's searches say they cost, and what they really read.
pub const TRACED: u32 = 7;
pub const METERED: u64 = 9;

/// As long as real ones, so that replies are worth compressing.
pub fn long_text() -> String {
    "An abstract. ".repeat(80)
}

pub struct FakeEngine {
    behave: Behave,
    storage: Meter,
    /// Reads per call.
    pub metered: AtomicU64,
    pub searches: Mutex<Vec<(Namespace, SearchRequest)>>,
    pub upserts: Mutex<Vec<Vec<Document>>>,
    pub deletes: Mutex<Vec<Vec<String>>>,
    pub opened: Mutex<Vec<Namespace>>,
    pub cache_drops: AtomicUsize,
}

impl FakeEngine {
    async fn act(&self) -> Result<()> {
        self.storage.reads.inc_by(self.metered.load(Ordering::SeqCst));
        match self.behave {
            Behave::Answer => Ok(()),
            Behave::Fail(error) => Err(error()),
            Behave::Take(time) => {
                tokio::time::sleep(time).await;
                Ok(())
            }
            Behave::Compute(time) => {
                std::thread::sleep(time);
                Ok(())
            }
            Behave::Throttled => {
                self.storage.pause_for(Duration::from_secs(60));
                Err(Error::Storage(SECRET.into()))
            }
            Behave::Panic => panic!("{SECRET}"),
        }
    }
}

fn hit() -> SearchHit {
    SearchHit {
        id: "2401.00001".into(),
        score: 0.5,
        title: "Cold storage".into(),
        text: long_text(),
        attrs: Attrs::from([
            ("year".into(), AttrValue::Int(2024)),
            ("categories".into(), AttrValue::List(vec!["cs.DB".into()])),
        ]),
        vector_rank: Some(1),
        text_rank: None,
    }
}

fn trace() -> QueryTrace {
    let read = StorageRead {
        trip: 1,
        stage: "codes".into(),
        key: "k".into(),
        requests: TRACED,
        bytes: 900,
        cache_hits: 0,
        start_us: 0,
        took_us: 5,
    };
    QueryTrace { total_us: 5, round_trips: 1, bytes_fetched: 900, reads: vec![read], ..Default::default() }
}

#[async_trait]
impl SearchService for FakeEngine {
    async fn upsert(&self, _: &Namespace, docs: Vec<Document>) -> Result<WriteAck> {
        self.act().await?;
        self.upserts.lock().unwrap().push(docs);
        Ok(WriteAck { seq: 7 })
    }
    async fn delete(&self, _: &Namespace, ids: Vec<String>) -> Result<WriteAck> {
        self.act().await?;
        self.deletes.lock().unwrap().push(ids);
        Ok(WriteAck { seq: 8 })
    }
    async fn search(&self, ns: &Namespace, req: SearchRequest) -> Result<SearchResponse> {
        self.searches.lock().unwrap().push((ns.clone(), req));
        self.act().await?;
        Ok(SearchResponse { hits: vec![hit()], trace: trace() })
    }
    async fn stats(&self, ns: &Namespace) -> Result<NamespaceStats> {
        self.opened.lock().unwrap().push(ns.clone());
        self.act().await?;
        let namespace = ns.as_str().to_owned();
        Ok(NamespaceStats { namespace, documents: 3, segments: 1, wal_entries: 0, epoch: 2, dim: DIM as u32 })
    }
    async fn drop_cache(&self) {
        self.cache_drops.fetch_add(1, Ordering::SeqCst);
    }
}

/// Knows every text except ones starting with "zzz".
#[derive(Default)]
pub struct FakeEmbedder {
    pub seen: Mutex<Vec<String>>,
}

impl TextEmbedder for FakeEmbedder {
    fn dim(&self) -> usize {
        DIM
    }
    fn encode(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.seen.lock().unwrap().extend_from_slice(texts);
        if texts.iter().any(|text| text.starts_with("zzz")) {
            return Err(Error::invalid("text 0 has no words the model knows"));
        }
        Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect())
    }
}

pub struct App {
    pub router: Router,
    pub state: AppState,
    pub engine: Arc<FakeEngine>,
    pub embedder: Arc<FakeEmbedder>,
    pub usage: Arc<dyn ObjectStore>,
}

pub fn config() -> Config {
    Config::parse(|name| (name == "COLDSEEK_ADMIN_TOKEN").then(|| TOKEN.to_owned())).unwrap()
}

pub fn app() -> App {
    app_with(Behave::Answer, |_| {})
}

pub fn app_with(behave: Behave, adjust: impl FnOnce(&mut Config)) -> App {
    let app = starting_app(behave, adjust);
    app.finish_starting();
    app.state.set_open();
    app
}

/// An app whose budget keeps its ledger in `usage`.
pub fn app_storing_usage_in(usage: Arc<dyn ObjectStore>) -> App {
    let app = App { usage, ..starting_app(Behave::Answer, |_| {}) };
    app.finish_starting();
    app
}

/// An app whose port is open while the model is still loading.
pub fn starting_app(behave: Behave, adjust: impl FnOnce(&mut Config)) -> App {
    let mut config = config();
    adjust(&mut config);
    // The kernel would count what other tests send.
    let state = AppState::with(&config, Arc::new(Traffic::estimated()), Arc::new(SystemTime::now));
    let engine = Arc::new(FakeEngine {
        behave,
        storage: state.storage().clone(),
        metered: AtomicU64::new(METERED),
        searches: Mutex::default(),
        upserts: Mutex::default(),
        deletes: Mutex::default(),
        opened: Mutex::default(),
        cache_drops: AtomicUsize::new(0),
    });
    let usage = Arc::new(InMemory::new());
    App { router: router(state.clone(), &config), state, engine, embedder: Arc::default(), usage }
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub text: String,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("{e}: {:?}", self.text))
    }
    pub fn code(&self) -> String {
        self.json()["error"]["code"].as_str().unwrap_or_else(|| panic!("no error code in {}", self.text)).to_owned()
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }
}

/// A request as it looks after passing Cloudflare and Render's balancer.
pub fn request(method: Method, path: &str, body: impl Into<Body>) -> Request<Body> {
    from_visitor(VISITOR, method, path, body)
}

/// `forwarded` is everything up to and including the visitor's own address.
pub fn from_visitor(forwarded: &str, method: Method, path: &str, body: impl Into<Body>) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("x-forwarded-for", format!("{forwarded}, 172.68.1.9, 10.20.30.40"))
        .body(body.into())
        .unwrap();
    request.extensions_mut().insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 1], 5000))));
    request
}

pub fn with_header(mut request: Request<Body>, name: &'static str, value: &str) -> Request<Body> {
    request.headers_mut().insert(name, value.parse().unwrap());
    request
}

/// As an MCP client sends it.
pub fn mcp_request(forwarded: &str, body: impl Into<Body>) -> Request<Body> {
    let request = from_visitor(forwarded, Method::POST, "/mcp", body);
    let request = with_header(request, "accept", "application/json, text/event-stream");
    with_header(request, "host", "coldseek.onrender.com")
}

impl App {
    pub fn finish_starting(&self) {
        let (service, embedder, usage) = (self.engine.clone(), self.embedder.clone(), self.usage.clone());
        self.state.set_backend(Backend { service, embedder, usage });
    }
    pub async fn send(&self, request: Request<Body>) -> Reply {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX).await.unwrap();
        Reply { status: parts.status, headers: parts.headers, text: String::from_utf8(bytes.to_vec()).unwrap() }
    }
    pub async fn search(&self, body: impl Into<Body>) -> Reply {
        self.send(request(Method::POST, "/v1/ns/arxiv/search", body)).await
    }
    pub async fn admin(&self, method: Method, path: &str, body: impl Into<Body>) -> Reply {
        self.send(with_header(request(method, path, body), "authorization", BEARER)).await
    }
}
