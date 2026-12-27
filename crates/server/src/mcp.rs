//! One read-only tool over MCP streamable HTTP. No sessions: every request
//! stands alone, so a restart loses nothing and idle clients cost no memory.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderName, HeaderValue, request::Parts},
    middleware::Next,
    response::Response,
};
use coldseek_core::{AttrValue, Filter, service::SearchHit};
use rmcp::{
    Json, ServerHandler,
    handler::server::{tool::Extension, wrapper::Parameters},
    schemars::{self, JsonSchema},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    client_ip::ClientKey,
    error::ApiError,
    extract::whole_body,
    search::{self, Caller, SearchParams},
    state::AppState,
};

const DEFAULT_PAPERS: usize = 5;
/// Lower than the HTTP cap: every abstract lands in a model's context window.
const MAX_PAPERS: usize = 20;
/// For ids and headers. Clients number their messages, or use a UUID.
const MAX_REPEATED: usize = 128;

pub type McpService = StreamableHttpService<PaperTools, NeverSessionManager>;

pub fn service(state: AppState) -> McpService {
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(state.limits().search_body_bytes)
        // The Host check defends servers on a private network from DNS
        // rebinding. This one is public, read-only and has no credentials, and
        // its host name is only known after deployment.
        .disable_allowed_hosts();
    StreamableHttpService::new(move || Ok(PaperTools { state: state.clone() }), Arc::default(), config)
}

/// The part of a message that comes back in every reply to it.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    id: serde_json::Value,
}

/// Refuses what costs bytes without being a search. Replies repeat the id and the
/// `Mcp-*` headers, so long ones would make this server send whatever it is sent.
pub async fn guard(State(state): State<AppState>, request: Request, next: Next) -> Result<Response, ApiError> {
    if state.is_ready() {
        search::admit(&state, state.backend().await).await?;
    }
    let is_long =
        |(name, value): (&HeaderName, &HeaderValue)| name.as_str().starts_with("mcp-") && value.len() > MAX_REPEATED;
    if request.headers().iter().any(is_long) {
        return Err(ApiError::invalid(format!("Mcp-* headers can have {MAX_REPEATED} characters")));
    }
    let (parts, body) = request.into_parts();
    let bytes = whole_body(Request::from_parts(parts.clone(), body), &state).await?;
    let message: Envelope =
        serde_json::from_slice(&bytes).map_err(|_| ApiError::invalid("the body is not a JSON-RPC message"))?;
    if message.id.to_string().len() > MAX_REPEATED {
        return Err(ApiError::invalid(format!("the id can have {MAX_REPEATED} characters")));
    }
    Ok(next.run(Request::from_parts(parts, Body::from(bytes))).await)
}

#[derive(Clone)]
pub struct PaperTools {
    state: AppState,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaperQuery {
    /// What to look for, in plain English. At most 512 characters.
    query: String,
    /// How many papers to return, from 1 to 20. Defaults to 5.
    #[serde(default)]
    k: Option<usize>,
    /// Only papers from this year or later.
    #[serde(default)]
    year_from: Option<i64>,
    /// Only papers from this year or earlier.
    #[serde(default)]
    year_to: Option<i64>,
    /// Only papers in this arXiv category, for example "cs.DB".
    #[serde(default)]
    category: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Papers {
    papers: Vec<Paper>,
}

#[derive(Debug, Serialize, JsonSchema)]
struct Paper {
    /// The arXiv id.
    id: String,
    url: String,
    title: String,
    #[serde(rename = "abstract")]
    summary: String,
    year: Option<i64>,
    categories: Vec<String>,
    score: f32,
}

impl PaperQuery {
    fn into_search(self) -> Result<SearchParams, ApiError> {
        let k = self.k.unwrap_or(DEFAULT_PAPERS);
        if k == 0 || k > MAX_PAPERS {
            return Err(ApiError::invalid(format!("k must be 1..={MAX_PAPERS}")));
        }
        let years = (self.year_from.is_some() || self.year_to.is_some()).then(|| Filter::Range {
            attr: "year".into(),
            gte: self.year_from,
            lte: self.year_to,
        });
        let category = self.category.map(|name| Filter::Eq { attr: "categories".into(), value: AttrValue::Str(name) });
        let parts: Vec<Filter> = years.into_iter().chain(category).collect();
        let filter = (!parts.is_empty()).then_some(Filter::And(parts));
        Ok(SearchParams { query: self.query, mode: Default::default(), k, filter, probes: None, fresh: false })
    }
}

impl From<SearchHit> for Paper {
    fn from(hit: SearchHit) -> Self {
        let year = match hit.attrs.get("year") {
            Some(AttrValue::Int(year)) => Some(*year),
            _ => None,
        };
        let categories = match hit.attrs.get("categories") {
            Some(AttrValue::List(names)) => names.clone(),
            _ => Vec::new(),
        };
        let url = format!("https://arxiv.org/abs/{}", hit.id);
        Self { id: hit.id, url, title: hit.title, summary: hit.text, year, categories, score: hit.score }
    }
}

#[tool_router]
impl PaperTools {
    #[tool(
        name = "search_papers",
        description = "Search arXiv papers by meaning and by keyword. Returns titles, abstracts and links, best first.",
        annotations(title = "Search papers", read_only_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn search_papers(
        &self,
        Parameters(query): Parameters<PaperQuery>,
        Extension(http): Extension<Parts>,
    ) -> Result<Json<Papers>, String> {
        self.search(query, &http).await.map(Json).map_err(|error| error.message.into_owned())
    }
}

impl PaperTools {
    async fn search(&self, query: PaperQuery, http: &Parts) -> Result<Papers, ApiError> {
        // The router names the caller before any request gets here.
        let client = *http.extensions.get::<ClientKey>().ok_or_else(ApiError::internal)?;
        let caller = Caller { client, is_owner: false };
        let reply = search::run(&self.state, caller, self.state.shown_namespace(), query.into_search()?).await?;
        Ok(Papers { papers: reply.response.hits.into_iter().map(Paper::from).collect() })
    }
}

#[tool_handler(name = "coldseek", instructions = "Searches a collection of arXiv papers. Read-only.")]
impl ServerHandler for PaperTools {}
