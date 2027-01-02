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
    build_command_record, build_env_record, build_event_record, build_interaction_record,
    build_project_record, build_queued_record, build_thread_record,
};
use crate::AppState;
use crate::auth::authenticate_desktop;
use crate::stdb_client::StoreError;
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::{IntoResponse, Response};
use cloudroom_host_state::now_ms;
use cloudroom_selfhost_protocol::StateError;
use http::{HeaderMap, StatusCode};
use serde::de::DeserializeOwned;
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

pub(super) fn parse_json_body<T: DeserializeOwned>(
    body: Result<Json<T>, JsonRejection>,
) -> Result<T, Response> {
    match body {
        Ok(Json(payload)) => Ok(payload),
        Err(JsonRejection::BytesRejection(err)) => {
            Err((err.status(), Json(json!({ "error": err.body_text() }))).into_response())
        }
        Err(rejection) => Err(bad_request(rejection.body_text())),
    }
}

fn store_result(result: Result<(), StoreError>) -> Response {
    match result {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(err) => map_store_err(err),
    }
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
    body: Result<Json<SyncProjectPayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let body = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    let rec = match build_project_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    store_result(state.store.upsert_project(rec).await)
}

pub async fn handle_sync_thread(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<SyncThreadPayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let body = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    let rec = match build_thread_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    store_result(state.store.upsert_thread_row(rec).await)
}

pub async fn handle_sync_event(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<SyncEventPayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let body = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    let items = match body {
        SyncEventPayload::Batch { events } => events,
        SyncEventPayload::Single(item) => vec![item],
    };
    let mut prepared = Vec::with_capacity(items.len());
    for item in items {
        match build_event_record(&item) {
            Ok(ev) => prepared.push(ev),
            Err(msg) => return bad_request(msg),
        }
    }
    let mut synced = 0usize;
    for event in prepared {
        if let Err(err) = state
            .store
            .append_thread_event(
                &event.thread_id,
                event.sequence,
                &event.kind,
                &event.payload_json,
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
    body: Result<Json<SyncEnvironmentPayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let body = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    let rec = match build_env_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    store_result(state.store.upsert_environment(rec).await)
}

pub async fn handle_sync_queued_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<SyncQueuedMessagePayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let body = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    let rec = match build_queued_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    store_result(state.store.upsert_queued_message(rec).await)
}

pub async fn handle_sync_interaction(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<SyncInteractionPayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let body = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    let rec = match build_interaction_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    store_result(state.store.upsert_interaction(rec).await)
}

pub async fn handle_sync_command(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<SyncCommandPayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let body = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    let rec = match build_command_record(&body, now_ms()) {
        Ok(r) => r,
        Err(msg) => return bad_request(msg),
    };
    store_result(state.store.upsert_cloud_command(rec).await)
}
