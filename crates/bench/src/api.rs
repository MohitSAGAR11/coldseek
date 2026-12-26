//! The HTTP API from the outside, timed the way a visitor would feel it.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use coldseek_core::{
    keys::Namespace,
    service::{Mode, QueryTrace, SearchHit},
};
use reqwest::{Client, StatusCode, header::RETRY_AFTER};
use serde::{Deserialize, Serialize};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const RATE_LIMIT_RETRIES: u32 = 20;
const DEFAULT_WAIT: Duration = Duration::from_secs(1);
const MAX_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize)]
pub struct SearchBody<'a> {
    pub query: &'a str,
    pub mode: Mode,
    pub k: usize,
    pub probes: Option<usize>,
    pub fresh: bool,
}

#[derive(Debug, Deserialize)]
pub struct SearchReply {
    pub hits: Vec<SearchHit>,
    pub trace: QueryTrace,
    pub embed_us: u64,
}

pub struct Timed {
    pub reply: SearchReply,
    /// From sending the request to receiving the last byte of the reply.
    pub client_us: u64,
    /// Requests refused before this one was accepted. Not part of the time.
    pub rate_limited: u32,
}

pub struct Api {
    client: Client,
    search_url: String,
}

impl Api {
    pub fn new(base: &str, ns: &Namespace) -> Result<Self> {
        let client = Client::builder().timeout(REQUEST_TIMEOUT).build()?;
        Ok(Self { client, search_url: format!("{}/v1/ns/{}/search", base.trim_end_matches('/'), ns.as_str()) })
    }

    pub async fn search(&self, body: &SearchBody<'_>) -> Result<Timed> {
        for rate_limited in 0..=RATE_LIMIT_RETRIES {
            let started = Instant::now();
            let response =
                self.client.post(&self.search_url).json(body).send().await.context("calling the search API")?;
            let status = response.status();
            let retry_after = response.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()?.parse().ok());
            let bytes = response.bytes().await.context("reading the reply")?;
            let client_us = started.elapsed().as_micros() as u64;
            if status == StatusCode::TOO_MANY_REQUESTS {
                tokio::time::sleep(retry_after.map_or(DEFAULT_WAIT, Duration::from_secs).min(MAX_WAIT)).await;
                continue;
            }
            if !status.is_success() {
                bail!("search failed with {status}: {}", String::from_utf8_lossy(&bytes));
            }
            let reply = serde_json::from_slice(&bytes).context("the reply doesn't match the documented format")?;
            return Ok(Timed { reply, client_us, rate_limited });
        }
        bail!("still rate limited after {RATE_LIMIT_RETRIES} retries, run against a server without a limit")
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering::SeqCst},
    };

    use axum::{Json, Router, http, response::IntoResponse, routing::post};
    use coldseek_core::service::{SearchRequest, SearchService};
    use serde_json::{Value, json};

    use super::*;
    use crate::testing::FakeEngine;

    /// Serves the search route of the contract. The first `refuse` calls get 429.
    pub async fn serve(engine: FakeEngine, refuse: u32) -> String {
        let (engine, calls) = (Arc::new(engine), Arc::new(AtomicU32::new(0)));
        let handler = move |Json(body): Json<Value>| {
            let (engine, calls) = (engine.clone(), calls.clone());
            async move {
                if calls.fetch_add(1, SeqCst) < refuse {
                    return (http::StatusCode::TOO_MANY_REQUESTS, [("retry-after", "0")], "slow down").into_response();
                }
                let mode: Mode = serde_json::from_value(body["mode"].clone()).unwrap();
                let request = SearchRequest {
                    mode,
                    text: body["query"].as_str().unwrap().into(),
                    vector: Some(engine.docs[0].vector.clone()),
                    k: body["k"].as_u64().unwrap() as usize,
                    filter: None,
                    probes: body["probes"].as_u64().map(|p| p as usize),
                    fresh: body["fresh"].as_bool().unwrap(),
                };
                let found = engine.search(&Namespace::new("test").unwrap(), request).await.unwrap();
                Json(json!({"hits": found.hits, "trace": found.trace, "embed_us": 5})).into_response()
            }
        };
        let app = Router::new().route("/v1/ns/test/search", post(handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{address}")
    }

    fn body(fresh: bool) -> SearchBody<'static> {
        SearchBody { query: "subject number3", mode: Mode::Text, k: 5, probes: None, fresh }
    }

    #[tokio::test]
    async fn the_trace_and_the_time_come_back() {
        let api = Api::new(&serve(FakeEngine::new(20), 0).await, &Namespace::new("test").unwrap()).unwrap();
        let timed = api.search(&body(true)).await.unwrap();
        assert_eq!(timed.reply.hits[0].id, "d3");
        assert_eq!((timed.reply.trace.round_trips, timed.reply.trace.bytes_fetched), (1, 4096));
        assert!(timed.client_us > 0 && timed.rate_limited == 0);
    }

    #[tokio::test]
    async fn rate_limited_calls_are_retried_and_counted() {
        let api = Api::new(&serve(FakeEngine::new(20), 3).await, &Namespace::new("test").unwrap()).unwrap();
        assert_eq!(api.search(&body(false)).await.unwrap().rate_limited, 3);
    }

    #[tokio::test]
    async fn other_failures_are_errors() {
        let api = Api::new(&serve(FakeEngine::new(1), 0).await, &Namespace::new("wrong").unwrap()).unwrap();
        assert!(api.search(&body(false)).await.err().unwrap().to_string().contains("404"));
    }
}
