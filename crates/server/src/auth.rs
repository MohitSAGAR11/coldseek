//! Bearer authentication. The owner may write, read the metrics, and search with
//! wider limits than guests.

use std::fmt;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use subtle::ConstantTimeEq;

use crate::{error::ApiError, state::AppState};

pub const MIN_TOKEN_BYTES: usize = 16;

/// Held in its own type so that no `Debug` output can print it.
#[derive(Clone)]
pub struct AdminToken(String);

impl AdminToken {
    /// A short token is refused: this endpoint is open to the whole internet.
    pub fn new(token: &str) -> Option<Self> {
        (token.len() >= MIN_TOKEN_BYTES).then(|| Self(token.to_owned()))
    }

    /// Time does not depend on how many leading bytes match. It does reveal the
    /// length, which is no help against a random token.
    fn matches(&self, given: &str) -> bool {
        self.0.as_bytes().ct_eq(given.as_bytes()).into()
    }
}

impl fmt::Debug for AdminToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AdminToken(hidden)")
    }
}

fn check(token: Option<&AdminToken>, headers: &HeaderMap) -> Result<(), ApiError> {
    let Some(token) = token else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "writes_disabled",
            "this needs the admin token, and the server has none",
        ));
    };
    let given = headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok()).and_then(bearer);
    match given {
        Some(given) if token.matches(given) => Ok(()),
        _ => Err(ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized", "a valid bearer token is required")),
    }
}

/// Whether the owner is asking. No token at all means a guest, but a wrong one is
/// an error, or a typing mistake would look like missing data.
pub fn is_owner(state: &AppState, headers: &HeaderMap) -> Result<bool, ApiError> {
    if !headers.contains_key(header::AUTHORIZATION) {
        return Ok(false);
    }
    check(state.admin_token(), headers).map(|()| true)
}

fn bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Runs before the body is read, so an anonymous caller can't make the server
/// buffer a large upload.
pub async fn require_admin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    match check(state.admin_token(), request.headers()) {
        Ok(()) => next.run(request).await,
        Err(error) => error.into_response(),
    }
}
