//! Routes and the layers around them.

use std::{any::Any, net::SocketAddr, time::Duration};

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, post_service},
};
use serde_json::json;
use tower_http::{
    CompressionLevel,
    catch_panic::CatchPanicLayer,
    compression::{
        CompressionLayer,
        predicate::{NotForContentType, Predicate, SizeAbove},
    },
    cors::CorsLayer,
};

use crate::{
    auth, client_ip::ClientKey, config::Config, error::ApiError, mcp, metrics, rate_limit::Cost, search,
    state::AppState, telemetry, writes,
};

const PREFLIGHT_MAX_AGE: Duration = Duration::from_secs(3600);
/// Shorter replies fit into one packet either way.
const COMPRESS_FROM: u16 = 1_000;

/// Expects a `ConnectInfo<SocketAddr>` on each request, as `serve::serve` adds.
pub fn router(state: AppState, config: &Config) -> Router {
    let limits = &config.limits;
    let guard = middleware::from_fn_with_state(state.clone(), mcp::guard);
    let reads = Router::new()
        .route("/v1/ns/{ns}/search", post(search::handle))
        .route("/mcp", post_service(mcp::service(state.clone())).route_layer(guard))
        .layer(DefaultBodyLimit::max(limits.search_body_bytes))
        .route("/v1/ns/{ns}/stats", get(search::stats));
    // The route layer runs only for these routes, so an unknown path stays a 404.
    let owner = Router::new()
        .route("/metrics", get(metrics::handle))
        .route("/v1/admin/cache/drop", post(writes::drop_cache))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth::require_admin));
    let writes = Router::new()
        .route("/v1/ns/{ns}/documents", post(writes::upsert).delete(writes::delete))
        .layer(DefaultBodyLimit::max(limits.write_body_bytes))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth::require_admin));

    let limited = reads
        .merge(owner)
        .layer(middleware::from_fn_with_state(state.clone(), answer_in_time))
        .merge(writes.layer(middleware::from_fn_with_state(state.clone(), write_in_time)))
        .layer(middleware::from_fn_with_state(state.clone(), identify));

    let app = Router::new()
        .route("/healthz", get(health))
        .merge(limited)
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such route") })
        .method_not_allowed_fallback(|| async {
            ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "this route needs another method")
        })
        .layer(CatchPanicLayer::custom(panicked))
        .layer(middleware::from_fn_with_state(state.clone(), telemetry::record))
        .layer(compression())
        .with_state(state);
    match &config.cors_origin {
        Some(origin) => app.layer(cors(origin.clone())),
        None => app,
    }
}

/// Not ready until the model is loaded, so a deploy that can't start is never
/// switched to.
async fn health(State(state): State<AppState>) -> Response {
    if state.is_ready() {
        Json(json!({"status": "ok"})).into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"status": "starting"}))).into_response()
    }
}

/// The fastest level, because a tenth of a CPU has to do it.
fn compression() -> CompressionLayer<impl Predicate> {
    let worth_it = SizeAbove::new(COMPRESS_FROM).and(NotForContentType::SSE);
    CompressionLayer::new().quality(CompressionLevel::Fastest).compress_when(worth_it)
}

/// The page only reads, so writes and the `Authorization` header stay off limits
/// to scripts in a browser.
fn cors(origin: HeaderValue) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(origin)
        .allow_methods([Method::GET, Method::POST])
        .allow_headers([header::CONTENT_TYPE])
        .expose_headers([header::RETRY_AFTER])
        .max_age(PREFLIGHT_MAX_AGE)
}

/// Names the caller for later layers, applies the limit every request pays, and
/// charges the caller for the reply.
async fn identify(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let client = ClientKey::identify(peer.ip(), request.headers());
    let is_owner = auth::is_owner(&state, request.headers()).unwrap_or(false);
    if let Err(error) = search::limit(&state, client, if is_owner { Cost::Owner } else { Cost::Any }) {
        return error.into_response();
    }
    request.extensions_mut().insert(client);
    let response = next.run(request).await;
    // Or someone who keeps asking would never get out of debt.
    if response.status() != StatusCode::TOO_MANY_REQUESTS {
        state.limiter().charge(client, telemetry::sent_for(&response));
    }
    response
}

async fn answer_in_time(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let limits = state.limits();
    let limit = if state.is_open() { limits.request_timeout } else { limits.opening_timeout };
    in_time(limit, ApiError::timeout, request, next).await
}

/// Once a write has started, only "unknown" is an honest answer.
async fn write_in_time(State(state): State<AppState>, request: Request, next: Next) -> Response {
    in_time(state.limits().write_timeout, ApiError::uncertain, request, next).await
}

/// Covers reading the body too, so a client that trickles bytes is cut off.
async fn in_time(limit: Duration, expired: fn() -> ApiError, request: Request, next: Next) -> Response {
    tokio::time::timeout(limit, next.run(request)).await.unwrap_or_else(|_| expired().into_response())
}

fn panicked(_: Box<dyn Any + Send + 'static>) -> Response {
    // The panic hook has already written the message and location to the log.
    ApiError::internal().into_response()
}
