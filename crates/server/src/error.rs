//! Errors as clients see them. Conversion from the engine's error is the one
//! place that decides what may leave the process.

use std::{borrow::Cow, time::Duration};

use axum::{
    Json,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use coldseek_core::Error;
use serde_json::json;

use crate::budget::{Period, Refusal};

/// Caller-supplied text can be echoed inside an error, so its size is bounded.
const MAX_MESSAGE_CHARS: usize = 300;

pub const UNCERTAIN_WRITE: &str = "the write may or may not have been saved; read it back before sending it again";

#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: Cow<'static, str>,
    pub retry_after: Option<Duration>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self { status, code, message: message.into(), retry_after: None }
    }
    pub fn invalid(message: impl AsRef<str>) -> Self {
        let short: String = message.as_ref().chars().take(MAX_MESSAGE_CHARS).collect();
        Self::new(StatusCode::BAD_REQUEST, "invalid_input", short)
    }
    pub fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "something went wrong on the server")
    }
    pub fn uncertain() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "uncertain", UNCERTAIN_WRITE)
    }
    pub fn timeout() -> Self {
        Self::new(StatusCode::GATEWAY_TIMEOUT, "timeout", "the request took too long")
    }
    pub fn overloaded() -> Self {
        let busy = "the server is busy; try again in a moment";
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "overloaded", busy).retry_in(Duration::from_secs(1))
    }
    pub fn rate_limited(wait: Duration) -> Self {
        let message = format!("too many requests; try again in {} s", whole_seconds(wait));
        Self::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message).retry_in(wait)
    }
    /// The visitor asking may not have used any of it, so this doesn't blame them.
    pub fn no_budget(refusal: Refusal) -> Self {
        match refusal {
            Refusal::UsedUp { period, wait } => {
                let message = match period {
                    Period::Day => {
                        "this demo runs on free plans and has used its share for today; it resets at 00:00 UTC"
                    }
                    Period::Month => "this demo runs on free plans and has used them up for this month",
                };
                Self::new(StatusCode::TOO_MANY_REQUESTS, "budget_used_up", message).retry_in(wait)
            }
            Refusal::StorageBusy { wait } => {
                let seconds = whole_seconds(wait);
                let message = format!("the free storage behind this demo needs a pause; try again in {seconds} s");
                Self::new(StatusCode::TOO_MANY_REQUESTS, "storage_busy", message).retry_in(wait)
            }
            Refusal::Unavailable { wait } => {
                let message = "the server can't tell what is left of its free plans, so searches wait";
                Self::new(StatusCode::SERVICE_UNAVAILABLE, "budget_unknown", message).retry_in(wait)
            }
        }
    }
    fn retry_in(self, wait: Duration) -> Self {
        Self { retry_after: Some(wait), ..self }
    }
}

/// Rounded up, because a client told to wait 0 seconds retries at once.
fn whole_seconds(wait: Duration) -> u64 {
    wait.as_secs() + u64::from(wait.subsec_nanos() > 0)
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        match error {
            Error::InvalidInput(message) => Self::invalid(message),
            // The inner text of the rest can name object keys or endpoints.
            Error::NotFound(detail) => {
                tracing::info!(detail, "not found");
                Self::new(StatusCode::NOT_FOUND, "not_found", "no such namespace or object")
            }
            Error::Conflict(detail) => {
                tracing::warn!(detail, "write conflict");
                Self::new(StatusCode::CONFLICT, "conflict", "another writer changed this namespace first; try again")
            }
            Error::Uncertain(detail) => {
                tracing::error!(detail, "write outcome unknown");
                Self::uncertain()
            }
            error @ (Error::Corrupt(_) | Error::Storage(_)) => {
                tracing::error!(%error, cause = ?error, "request failed");
                Self::internal()
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({"error": {"code": self.code, "message": self.message}});
        let mut response = (self.status, Json(body)).into_response();
        if let Some(wait) = self.retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(whole_seconds(wait)));
        }
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}
