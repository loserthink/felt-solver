//! HTTP route handlers for the mirrored contract (`api/solver_api.yaml`) plus
//! `/healthz` (liveness; not part of the contract).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use serde::Serialize;

use crate::cache::{CacheEntry, EntryStatus, SolveQueue};
use crate::error::ApiError;
use crate::key::solve_key;
use crate::spot::{self, Spot};

#[derive(Clone)]
pub struct AppState {
    pub queue: Arc<SolveQueue>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/solve", post(post_solve))
        .route("/solution/:key", get(get_solution))
        .with_state(state)
}

async fn healthz() -> impl IntoResponse {
    StatusCode::OK
}

#[derive(Serialize)]
struct QueueStatusBody {
    key: String,
    status: &'static str,
}

fn status_label(status: &EntryStatus) -> &'static str {
    match status {
        EntryStatus::Queued => "queued",
        EntryStatus::Solving => "solving",
    }
}

async fn post_solve(
    State(state): State<AppState>,
    Json(spot): Json<Spot>,
) -> Result<Response, ApiError> {
    if let Err(validation_err) = spot::validate(&spot) {
        return Err(ApiError::validation(validation_err));
    }

    let key = solve_key(&spot);

    // Atomic check-then-reserve: `get_or_reserve` returns the existing entry
    // (cache hit or already in flight) under a single lock acquisition, or
    // reserves the key as `Pending(Queued)` and returns `None` to mark this
    // request as the one responsible for enqueuing. This closes the race
    // where two concurrent requests for the same brand-new Spot could both
    // observe a miss and both enqueue (and double-solve) the same key.
    if let Some(entry) = state.queue.store().get_or_reserve(&key).await {
        return Ok(entry_to_response(&key, entry));
    }

    if state.queue.enqueue(key.clone(), spot).await.is_err() {
        return Err(ApiError::internal("solve queue is full".to_string()));
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(QueueStatusBody {
            key,
            status: "queued",
        }),
    )
        .into_response())
}

async fn get_solution(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Result<Response, ApiError> {
    match state.queue.store().get(&key).await {
        Some(entry) => Ok(entry_to_response(&key, entry)),
        None => Err(ApiError::not_found(&key)),
    }
}

fn entry_to_response(key: &str, entry: CacheEntry) -> Response {
    match entry {
        CacheEntry::Done(solution) => (StatusCode::OK, Json(solution)).into_response(),
        CacheEntry::Pending(status) => (
            StatusCode::ACCEPTED,
            Json(QueueStatusBody {
                key: key.to_string(),
                status: status_label(&status),
            }),
        )
            .into_response(),
        CacheEntry::Failed(message) => ApiError::over_budget("spot", message).into_response(),
    }
}
