//! Logging setup and the per-request log line.

use std::{
    io::{self, IsTerminal},
    time::Instant,
};

use axum::{
    extract::{MatchedPath, Request, State},
    http::HeaderMap,
    middleware::Next,
    response::Response,
};
use http_body::Body as _;
use tracing::Instrument;
use tracing_subscriber::EnvFilter;

use crate::{state::AppState, traffic::SENT_PER_REPLY};

/// Set by Render, and shown in its own request log.
const REQUEST_ID: &str = "rndr-id";
const MAX_REQUEST_ID: usize = 64;

/// JSON for log collectors, plain text for people. `RUST_LOG` changes the level.
pub fn init() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    if io::stdout().is_terminal() {
        builder.init();
    } else {
        builder.json().flatten_event(true).with_span_list(false).init();
    }
}

/// Logs the route pattern and never the raw path, headers or address: those
/// hold secrets, personal data, or whatever a stranger typed.
pub async fn record(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request.extensions().get::<MatchedPath>().map_or("unmatched", MatchedPath::as_str).to_owned();
    let span = tracing::info_span!("request", %method, route, id = request_id(request.headers()));
    let started = Instant::now();
    let response = next.run(request).instrument(span.clone()).await;
    let status = response.status();
    state.metrics().http(&method, &route, status);
    state.traffic().replied(sent_for(&response));
    let took_ms = started.elapsed().as_millis() as u64;
    let _entered = span.enter();
    // The platform polls this one every few seconds.
    if route == "/healthz" {
        tracing::debug!(status = status.as_u16(), took_ms, "handled");
    } else {
        tracing::info!(status = status.as_u16(), took_ms, "handled");
    }
    response
}

/// Bytes that a reply puts on the wire, roughly.
pub fn sent_for(response: &Response) -> u64 {
    let size = response.body().size_hint();
    size.upper().unwrap_or(size.lower()) + SENT_PER_REPLY
}

fn request_id(headers: &HeaderMap) -> &str {
    let id = headers.get(REQUEST_ID).and_then(|value| value.to_str().ok()).unwrap_or_default();
    let plain = id.len() <= MAX_REQUEST_ID && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if plain { id } else { "" }
}
