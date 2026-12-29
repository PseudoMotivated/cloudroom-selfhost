use super::{internal_error, unauthorized};
use crate::AppState;
use crate::auth::authenticate_desktop;
use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;

pub async fn handle_snapshot(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let projects = match state.store.list_projects().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let environments = match state.store.list_environments().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let threads = match state.store.list_threads().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let sandboxes = match state.store.list_sandboxes().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let loops = match state.store.list_loops().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let pending_loop_runs = match state.store.list_pending_loop_runs().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let queued_messages = match state.store.list_queued_messages().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let interactions = match state.store.list_interactions().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };
    let commands = match state.store.list_cloud_commands().await {
        Ok(v) => v,
        Err(err) => return internal_error(err.to_string()),
    };

    let safe_sandboxes: Vec<Value> = sandboxes
        .iter()
        .map(|s| {
            json!({
                "threadId": s.thread_id,
                "sandboxName": s.sandbox_name,
                "corePort": s.core_port.get(),
                "sessionId": s.session_id(),
                "parentThreadId": s.parent_thread_id,
                "desiredState": s.desired_state.as_str(),
                "actualState": s.lifecycle.label(),
                "gpuAttached": s.gpu_attached,
                "updatedAtMs": s.updated_at_ms
            })
        })
        .collect();

    let safe_loops: Vec<Value> = loops
        .iter()
        .map(|l| {
            json!({
                "id": l.id,
                "projectId": l.project_id,
                "name": l.name,
                "mode": l.mode,
                "paused": l.mode.is_paused(),
                "intervalSecs": l.mode.interval_secs(),
                "lastRunAtMs": l.last_run_at_ms,
                "updatedAtMs": l.updated_at_ms
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "consolidationPhase": "2A",
            "counts": {
                "projects": projects.len(),
                "environments": environments.len(),
                "threads": threads.len(),
                "sandboxes": sandboxes.len(),
                "loops": loops.len(),
                "pendingLoopRuns": pending_loop_runs.len(),
                "queuedMessages": queued_messages.len(),
                "pendingInteractions": interactions.len(),
                "cloudCommands": commands.len()
            },
            "projects": projects,
            "environments": environments,
            "threads": threads,
            "sandboxes": safe_sandboxes,
            "loops": safe_loops,
            "queuedMessages": queued_messages,
            "pendingInteractions": interactions,
            "cloudCommands": commands
        })),
    )
        .into_response()
}

pub async fn handle_thread_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(thread_id): Path<String>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    match state.store.list_thread_events(&thread_id).await {
        Ok(events) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "events": events })),
        )
            .into_response(),
        Err(err) => internal_error(err.to_string()),
    }
}
