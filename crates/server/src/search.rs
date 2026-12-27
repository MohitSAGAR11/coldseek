//! The search path, shared by the HTTP route and the MCP tool so that both are
//! held to the same limits.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{Extension, Json, extract::State};
use coldseek_core::{
    Error, Filter,
    keys::Namespace,
    service::{MAX_K, Mode, NamespaceStats, SearchRequest, SearchResponse},
};
use serde::{Deserialize, Serialize};

use crate::{
    budget::Reservation,
    client_ip::ClientKey,
    config::Limits,
    error::ApiError,
    extract::{ApiJson, Ns},
    metrics::{SearchOutcome, requests},
    rate_limit::Cost,
    state::{AppState, TextEmbedder},
};

const DEFAULT_K: usize = 10;

/// Unknown fields are refused, so a misspelt option is an error and not a
/// search that quietly ignored it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchParams {
    pub query: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default = "default_k")]
    pub k: usize,
    #[serde(default)]
    pub filter: Option<Filter>,
    #[serde(default)]
    pub probes: Option<usize>,
    #[serde(default)]
    pub fresh: bool,
}

fn default_k() -> usize {
    DEFAULT_K
}

#[derive(Debug, Serialize)]
pub struct SearchReply {
    #[serde(flatten)]
    pub response: SearchResponse,
    pub embed_us: u64,
}

impl SearchParams {
    fn validate(&self, limits: &Limits) -> Result<(), ApiError> {
        if self.query.trim().is_empty() {
            return Err(ApiError::invalid("query is empty"));
        }
        if self.query.chars().count() > limits.query_chars {
            return Err(ApiError::invalid(format!("query is longer than {} characters", limits.query_chars)));
        }
        if self.k == 0 || self.k > MAX_K {
            return Err(ApiError::invalid(format!("k must be 1..={MAX_K}")));
        }
        if self.probes.is_some_and(|probes| probes == 0 || probes > limits.probes) {
            return Err(ApiError::invalid(format!("probes must be 1..={}", limits.probes)));
        }
        Ok(self.filter.as_ref().map_or(Ok(()), Filter::validate)?)
    }
}

pub async fn handle(
    State(state): State<AppState>,
    Extension(client): Extension<ClientKey>,
    Ns(ns): Ns,
    ApiJson(params): ApiJson<SearchParams>,
) -> Result<Json<SearchReply>, ApiError> {
    run(&state, client, &ns, params).await.map(Json)
}

/// Asks storage whether anything changed, as a search does, so it counts as one.
pub async fn stats(
    State(state): State<AppState>,
    Extension(client): Extension<ClientKey>,
    Ns(ns): Ns,
) -> Result<Json<NamespaceStats>, ApiError> {
    limit(&state, client, Cost::Search)?;
    read_stats(&state, &ns).await.map(Json)
}

/// Opens the namespace if it isn't yet, and pays for what that reads.
pub async fn read_stats(state: &AppState, ns: &Namespace) -> Result<NamespaceStats, ApiError> {
    let service = &state.backend().await.service;
    let held = hold(state)?;
    let found = service.stats(ns).await;
    if matches!(found, Ok(_) | Err(Error::NotFound(_))) {
        held.settle_by_meter();
    }
    Ok(found?)
}

pub async fn run(
    state: &AppState,
    client: ClientKey,
    ns: &Namespace,
    params: SearchParams,
) -> Result<SearchReply, ApiError> {
    params.validate(state.limits())?;
    limit(state, client, if params.fresh { Cost::FreshSearch } else { Cost::Search })?;
    let Ok(_slot) = state.search_slots().try_acquire() else {
        state.metrics().shed();
        return Err(ApiError::overloaded());
    };
    let (mode, fresh, query_chars) = (params.mode, params.fresh, params.query.chars().count());
    tracing::debug!(query = params.query, "search");

    let started = Instant::now();
    let result = execute(state, ns, params).await;
    let took = started.elapsed();
    let reply = result.inspect_err(|_| state.metrics().search(mode, SearchOutcome::Failed, took))?;
    state.metrics().search(mode, SearchOutcome::Answered, took);
    state.metrics().storage(&reply.response.trace);
    let trace = &reply.response.trace;
    tracing::info!(
        namespace = ns.as_str(),
        ?mode,
        fresh,
        query_chars,
        hits = reply.response.hits.len(),
        round_trips = trace.round_trips,
        bytes_fetched = trace.bytes_fetched,
        embed_us = reply.embed_us,
        took_ms = took.as_millis() as u64,
        "searched"
    );
    Ok(reply)
}

pub fn limit(state: &AppState, client: ClientKey, cost: Cost) -> Result<(), ApiError> {
    state.limiter().check(client, cost).map_err(|wait| {
        state.metrics().rate_limited(cost.as_str());
        ApiError::rate_limited(wait)
    })
}

/// Holds a share of the storage budget until the call it is for is paid for.
/// Dropped unpaid, it is charged for the worst.
fn hold(state: &AppState) -> Result<Reservation, ApiError> {
    state.budget().reserve().map_err(|wait| {
        state.metrics().rate_limited("storage_budget");
        ApiError::budget_used_up(wait)
    })
}

async fn execute(state: &AppState, ns: &Namespace, params: SearchParams) -> Result<SearchReply, ApiError> {
    let backend = state.backend().await;
    let (vector, embed_time) = match params.mode {
        Mode::Text => (None, Duration::ZERO),
        Mode::Hybrid | Mode::Vector => {
            let started = Instant::now();
            let vectors = embed(&backend.embedder, vec![params.query.clone()]).await.map_err(unknown_words)?;
            (vectors.into_iter().next(), started.elapsed())
        }
    };
    let request = SearchRequest {
        mode: params.mode,
        text: params.query,
        vector,
        k: params.k,
        filter: params.filter,
        probes: params.probes,
        fresh: params.fresh,
    };
    request.validate()?;
    let held = hold(state)?;
    let found = backend.service.search(ns, request).await;
    match &found {
        Ok(response) => held.settle(requests(&response.trace)),
        // Costs one read, and names are free to make up.
        Err(Error::NotFound(_)) => held.settle_by_meter(),
        Err(_) => drop(held),
    }
    Ok(SearchReply { response: found?, embed_us: embed_time.as_micros() as u64 })
}

/// Runs the model on the blocking pool, so a large batch can't stall other
/// connections.
pub async fn embed(embedder: &Arc<dyn TextEmbedder>, texts: Vec<String>) -> Result<Vec<Vec<f32>>, Error> {
    let embedder = Arc::clone(embedder);
    tokio::task::spawn_blocking(move || embedder.encode(&texts))
        .await
        .unwrap_or_else(|error| Err(Error::corrupt(format!("the embedding task died: {error}"))))
}

/// The model numbers the texts it was given, which means nothing to someone who
/// sent one query.
fn unknown_words(error: Error) -> ApiError {
    match error {
        Error::InvalidInput(_) => ApiError::invalid("the query has no words the search model knows"),
        other => other.into(),
    }
}
