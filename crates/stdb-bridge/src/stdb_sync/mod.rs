mod consolidate;
mod payloads;
mod snapshot;

pub use consolidate::{ConsolidateBatchPayload, handle_consolidate_batch};
pub use payloads::{
    SyncCommandPayload, SyncEnvironmentPayload, SyncEventItem, SyncEventPayload,
    SyncInteractionPayload, SyncProjectPayload, SyncQueuedMessagePayload, SyncThreadPayload,
};
pub use snapshot::{handle_snapshot, handle_thread_events};

use self::payloads::{
    build_command_record, build_env_record, build_interaction_record, build_queued_record,
};
use crate::AppState;
use crate::auth::authenticate_desktop;
use crate::stdb_client::{ProjectRecord, StoreError, ThreadRowRecord, now_ms};
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use cloudroom_selfhost_protocol::{StateError, ThreadLifecycleState};
use http::{HeaderMap, StatusCode};
use serde_json::json;
use std::sync::Arc;

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Unauthorized.", "code": "desktop_signed_out" })),
    )
        .into_response()
}

fn bad_request(msg: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": msg.into() })),
    )
        .into_response()
}

fn conflict(msg: impl Into<String>) -> Response {
    (StatusCode::CONFLICT, Json(json!({ "error": msg.into() }))).into_response()
}

fn internal_error(msg: impl Into<String>) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": msg.into() })),
    )
        .into_response()
}

fn map_store_err(err: StoreError) -> Response {
    match err {
        StoreError::InvalidState(e @ StateError::IllegalTransition { .. }) => {
            conflict(e.to_string())
        }
        StoreError::InvalidState(e) => bad_request(e.to_string()),
        StoreError::Remote { body, .. }
            if body.to_ascii_lowercase().contains("illegal transition") =>
        {
            conflict(body)
        }
        StoreError::Remote { body, .. } if body.to_ascii_lowercase().contains("invalid value") => {
            bad_request(body)
        }
        other => internal_error(other.to_string()),
    }
}

pub async fn handle_sync_project(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SyncProjectPayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    if body.id.trim().is_empty() || body.name.trim().is_empty() {
        return bad_request("id and name are required.");
    }
    let now = now_ms();
    let rec = ProjectRecord {
        id: body.id.trim().to_owned(),
        name: body.name.trim().to_owned(),
        repo_url: body.repo_url.filter(|s| !s.trim().is_empty()),
        default_branch: body.default_branch.filter(|s| !s.trim().is_empty()),
        created_at_ms: now,
        updated_at_ms: now,
    };
    match state.store.upsert_project(rec).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => map_store_err(err),
    }
}

pub async fn handle_sync_thread(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SyncThreadPayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    if body.id.trim().is_empty() || body.project_id.trim().is_empty() {
        return bad_request("id and projectId are required.");
    }
    let status = match ThreadLifecycleState::parse(&body.status) {
        Ok(valid) => valid,
        Err(err) => return bad_request(err.to_string()),
    };
    let now = now_ms();
    let rec = ThreadRowRecord {
        id: body.id.trim().to_owned(),
        project_id: body.project_id.trim().to_owned(),
        title: body.title.filter(|s| !s.trim().is_empty()),
        status,
        parent_thread_id: body.parent_thread_id.filter(|s| !s.trim().is_empty()),
        sandbox_thread_id: body.sandbox_thread_id.filter(|s| !s.trim().is_empty()),
        created_at_ms: now,
        updated_at_ms: now,
    };
    match state.store.upsert_thread_row(rec).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => map_store_err(err),
    }
}

pub async fn handle_sync_event(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SyncEventPayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let items = match body {
        SyncEventPayload::Batch { events } => events,
        SyncEventPayload::Single(item) => vec![item],
    };
    let mut synced = 0usize;
    for item in items {
        if item.thread_id.trim().is_empty() || item.kind.trim().is_empty() {
            return bad_request("threadId and kind are required on every event.");
        }
        let payload_json = match item.payload_json {
            Some(raw) => raw,
            None => item
                .payload
                .map(|v| v.to_string())
                .unwrap_or_else(|| "{}".to_owned()),
        };
        if let Err(err) = state
            .store
            .append_thread_event(
                item.thread_id.trim(),
                item.sequence,
                item.kind.trim(),
                &payload_json,
            )
            .await
        {
            return map_store_err(err);
        }
        synced += 1;
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "synced": synced })),
    )
        .into_response()
}

pub async fn handle_sync_environment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SyncEnvironmentPayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let rec = match build_env_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    match state.store.upsert_environment(rec).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => map_store_err(err),
    }
}

pub async fn handle_sync_queued_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SyncQueuedMessagePayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let rec = match build_queued_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    match state.store.upsert_queued_message(rec).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => map_store_err(err),
    }
}

pub async fn handle_sync_interaction(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SyncInteractionPayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let rec = match build_interaction_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    match state.store.upsert_interaction(rec).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => map_store_err(err),
    }
}

pub async fn handle_sync_command(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<SyncCommandPayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let rec = match build_command_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    match state.store.upsert_cloud_command(rec).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => map_store_err(err),
    }
}
