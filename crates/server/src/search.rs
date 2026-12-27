//! The search path, shared by the HTTP route and the MCP tool so that both are
//! held to the same limits.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::request::Parts,
};
use coldseek_core::{
    Error, Filter,
    keys::Namespace,
    service::{MAX_K, Mode, NamespaceStats, SearchRequest, SearchResponse},
};
use serde::{Deserialize, Serialize};
use tracing::Instrument;

use crate::{
    auth,
    budget::Refusal,
    client_ip::ClientKey,
    config::Limits,
    error::ApiError,
    extract::{ApiJson, Ns},
    metrics::{SearchOutcome, requests},
    rate_limit::Cost,
    state::{AppState, Backend, TextEmbedder},
    traffic::SENT_PER_READ,
};

const DEFAULT_K: usize = 10;
/// What a new search reads on a million papers, on average.
const READS_PER_SEARCH: u64 = 60;
/// What asking whether anything has changed reads.
const READS_PER_CHECK: u64 = 4;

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

/// Who is asking. The owner has shown the admin token.
#[derive(Debug, Clone, Copy)]
pub struct Caller {
    pub client: ClientKey,
    pub is_owner: bool,
}

impl FromRequestParts<AppState> for Caller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        // The router names the client before any request gets here.
        let client = *parts.extensions.get::<ClientKey>().ok_or_else(ApiError::internal)?;
        Ok(Self { client, is_owner: auth::is_owner(state, &parts.headers)? })
    }
}

impl SearchParams {
    fn validate(&self, limits: &Limits, is_owner: bool) -> Result<(), ApiError> {
        if self.query.trim().is_empty() {
            return Err(ApiError::invalid("query is empty"));
        }
        if self.query.chars().count() > limits.query_chars {
            return Err(ApiError::invalid(format!("query is longer than {} characters", limits.query_chars)));
        }
        let most = if is_owner { MAX_K } else { limits.guest_k };
        if self.k == 0 || self.k > most {
            return Err(ApiError::invalid(format!("k must be 1..={most}")));
        }
        if self.probes.is_some_and(|probes| probes == 0 || probes > limits.probes) {
            return Err(ApiError::invalid(format!("probes must be 1..={}", limits.probes)));
        }
        let Some(filter) = &self.filter else { return Ok(()) };
        // Bounds the depth, so it has to come first.
        filter.validate()?;
        let most = limits.guest_filter_conditions;
        if !is_owner && conditions(filter) > most {
            return Err(ApiError::invalid(format!("a filter can have at most {most} conditions")));
        }
        Ok(())
    }
}

/// Every one costs time for each document, and so does every value in a list.
fn conditions(filter: &Filter) -> usize {
    match filter {
        Filter::And(parts) | Filter::Or(parts) => 1 + parts.iter().map(conditions).sum::<usize>(),
        Filter::Not(part) => 1 + conditions(part),
        Filter::In { values, .. } => values.len().max(1),
        Filter::Eq { .. } | Filter::Range { .. } => 1,
    }
}

pub async fn handle(
    State(state): State<AppState>,
    caller: Caller,
    Ns(ns): Ns,
    ApiJson(params): ApiJson<SearchParams>,
) -> Result<Json<SearchReply>, ApiError> {
    run(&state, caller, &ns, params).await.map(Json)
}

/// Asks storage whether anything changed, as a search does, so it counts as one.
pub async fn stats(
    State(state): State<AppState>,
    caller: Caller,
    Ns(ns): Ns,
) -> Result<Json<NamespaceStats>, ApiError> {
    admit_caller(&state, caller, &ns, Cost::Search)?;
    let shared = state.clone();
    let stats = to_the_end(async move {
        let stats = read_stats(&shared, &ns, caller.is_owner).await;
        shared.limiter().charge(caller.client, READS_PER_CHECK * SENT_PER_READ);
        stats
    });
    stats.await.map(Json)
}

/// Opens the namespace if it isn't yet.
pub async fn read_stats(state: &AppState, ns: &Namespace, is_owner: bool) -> Result<NamespaceStats, ApiError> {
    let backend = state.backend().await;
    if !is_owner {
        admit(state, backend).await?;
    }
    backend.service.stats(ns).await.map_err(|error| failed(state, error))
}

pub async fn run(
    state: &AppState,
    caller: Caller,
    ns: &Namespace,
    params: SearchParams,
) -> Result<SearchReply, ApiError> {
    params.validate(state.limits(), caller.is_owner)?;
    admit_caller(state, caller, ns, if params.fresh { Cost::FreshSearch } else { Cost::Search })?;
    let Ok(slot) = state.search_slots().clone().try_acquire_owned() else {
        state.metrics().shed();
        return Err(ApiError::overloaded());
    };
    tracing::debug!(query = params.query, "search");
    let (state, ns) = (state.clone(), ns.clone());
    to_the_end(async move {
        let _slot = slot;
        search(&state, caller, &ns, params).await
    })
    .await
}

/// Finishes the work even if the caller hangs up or runs out of time, so that it
/// always holds its place while it runs and is always paid for.
async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(work.in_current_span()).await.unwrap_or_else(|error| {
        tracing::error!(%error, "a search task died");
        Err(ApiError::internal())
    })
}

async fn search(
    state: &AppState,
    caller: Caller,
    ns: &Namespace,
    params: SearchParams,
) -> Result<SearchReply, ApiError> {
    let (mode, fresh, query_chars) = (params.mode, params.fresh, params.query.chars().count());
    let started = Instant::now();
    let result = execute(state, caller, ns, params).await;
    let took = started.elapsed();
    let reply = result.inspect_err(|_| state.metrics().search(mode, SearchOutcome::Failed, took))?;
    let trace = &reply.response.trace;
    state.metrics().search(mode, SearchOutcome::Answered, took);
    state.metrics().storage(trace);
    tracing::info!(
        namespace = ns.as_str(),
        ?mode,
        fresh,
        query_chars,
        hits = reply.response.hits.len(),
        round_trips = trace.round_trips,
        requests = requests(trace),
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

/// Guests see one namespace and have limits of their own. Nothing is read for
/// other names, which are private.
fn admit_caller(state: &AppState, caller: Caller, ns: &Namespace, cost: Cost) -> Result<(), ApiError> {
    if caller.is_owner {
        return Ok(());
    }
    if ns != state.shown_namespace() {
        return Err(Error::NotFound(format!("namespace {} is not on show", ns.as_str())).into());
    }
    limit(state, caller.client, cost)
}

/// Makes sure the free plans have something left for a guest.
pub async fn admit(state: &AppState, backend: &Backend) -> Result<(), ApiError> {
    state.budget().admit(backend.usage.as_ref()).await.map_err(|refusal| {
        state.metrics().rate_limited("budget");
        ApiError::no_budget(refusal)
    })
}

/// If storage has just refused to answer, says when to come back.
fn failed(state: &AppState, error: Error) -> ApiError {
    match state.storage().pause() {
        Some(wait) if matches!(error, Error::Storage(_)) => {
            tracing::warn!(%error, "storage is busy");
            ApiError::no_budget(Refusal::StorageBusy { wait })
        }
        _ => error.into(),
    }
}

async fn execute(
    state: &AppState,
    caller: Caller,
    ns: &Namespace,
    params: SearchParams,
) -> Result<SearchReply, ApiError> {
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
    if !caller.is_owner {
        admit(state, backend).await?;
    }
    let found = backend.service.search(ns, request).await;
    // A failed search doesn't say what it read.
    let reads = found.as_ref().map_or(READS_PER_SEARCH, |response| requests(&response.trace));
    state.limiter().charge(caller.client, reads * SENT_PER_READ);
    let response = found.map_err(|error| failed(state, error))?;
    Ok(SearchReply { response, embed_us: embed_time.as_micros() as u64 })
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
