//! Authenticated writes.

use std::{collections::BTreeSet, future::Future};

use axum::{Json, extract::State, http::StatusCode};
use coldseek_core::{Attrs, Document, Error, service::WriteAck, types::MAX_ID_BYTES};
use coldseek_embed::document_text;
use serde::Deserialize;
use tokio::sync::OwnedSemaphorePermit;

use crate::{
    error::ApiError,
    extract::{ApiJson, Ns},
    search::embed,
    state::{AppState, Backend},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpsertBody {
    documents: Vec<NewDocument>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NewDocument {
    id: String,
    title: String,
    text: String,
    #[serde(default)]
    attrs: Attrs,
    /// Computed from the title and text when absent.
    #[serde(default)]
    vector: Option<Vec<f32>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteBody {
    ids: Vec<String>,
}

pub async fn upsert(
    State(state): State<AppState>,
    Ns(ns): Ns,
    ApiJson(body): ApiJson<UpsertBody>,
) -> Result<Json<WriteAck>, ApiError> {
    check_batch(body.documents.len(), state.limits().batch_items)?;
    let slot = write_slot(&state)?;
    let backend = state.backend().await;
    let documents = prepare(backend, body.documents).await?;
    let service = backend.service.clone();
    commit(slot, async move { service.upsert(&ns, documents).await }).await
}

pub async fn delete(
    State(state): State<AppState>,
    Ns(ns): Ns,
    ApiJson(body): ApiJson<DeleteBody>,
) -> Result<Json<WriteAck>, ApiError> {
    check_batch(body.ids.len(), state.limits().batch_items)?;
    if body.ids.iter().any(|id| id.is_empty() || id.len() > MAX_ID_BYTES) {
        return Err(ApiError::invalid(format!("every id must be 1..={MAX_ID_BYTES} bytes")));
    }
    let slot = write_slot(&state)?;
    let service = state.backend().await.service.clone();
    commit(slot, async move { service.delete(&ns, body.ids).await }).await
}

pub async fn drop_cache(State(state): State<AppState>) -> StatusCode {
    state.backend().await.service.drop_cache().await;
    StatusCode::NO_CONTENT
}

fn check_batch(items: usize, max: usize) -> Result<(), ApiError> {
    if items == 0 || items > max {
        return Err(ApiError::invalid(format!("send 1..={max} items at a time")));
    }
    Ok(())
}

fn write_slot(state: &AppState) -> Result<OwnedSemaphorePermit, ApiError> {
    state.write_slots().clone().try_acquire_owned().map_err(|_| ApiError::overloaded())
}

/// Fills in missing vectors and applies the size limits.
async fn prepare(backend: &Backend, documents: Vec<NewDocument>) -> Result<Vec<Document>, ApiError> {
    let ids: BTreeSet<&str> = documents.iter().map(|document| document.id.as_str()).collect();
    if ids.len() != documents.len() {
        return Err(ApiError::invalid("the same id appears twice in one batch"));
    }
    let texts: Vec<String> = documents
        .iter()
        .filter(|document| document.vector.is_none())
        .map(|document| document_text(&document.title, &document.text))
        .collect();
    let mut computed = embed(&backend.embedder, texts).await?.into_iter();
    let dim = backend.embedder.dim();
    let filled = documents.into_iter().map(|new| {
        let vector = new.vector.or_else(|| computed.next()).unwrap_or_default();
        Document { id: new.id, vector, title: new.title, text: new.text, attrs: new.attrs }.validated(dim)
    });
    Ok(filled.collect::<Result<_, Error>>()?)
}

/// Runs a write in its own task, so that a timeout or a closed connection
/// abandons the reply and never the write itself half way through.
async fn commit(
    slot: OwnedSemaphorePermit,
    write: impl Future<Output = Result<WriteAck, Error>> + Send + 'static,
) -> Result<Json<WriteAck>, ApiError> {
    let task = tokio::spawn(async move {
        let _slot = slot;
        write.await
    });
    match task.await {
        Ok(result) => Ok(Json(result?)),
        Err(error) => {
            tracing::error!(%error, "a write task died");
            Err(ApiError::uncertain())
        }
    }
}
