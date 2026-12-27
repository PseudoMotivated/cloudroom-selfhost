use crate::AppState;
use crate::auth::authenticate_desktop;
use crate::stdb_client::{
    CloudCommandRecord, EnvironmentRowRecord, PendingInteractionRecord, ProjectRecord,
    QueuedMessageRecord, StoreError, ThreadRowRecord, now_ms,
};
use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use cloudroom_selfhost_protocol::{
    ClaimedMessage, CloudCommandKind, CloudCommandState, EnvironmentLifecycle, InteractionState,
    QueuedMessageState, StateError, ThreadLifecycleState,
};
use http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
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
        StoreError::Remote { body, .. } if body.to_ascii_lowercase().contains("illegal transition") => {
            conflict(body)
        }
        StoreError::Remote { body, .. } if body.to_ascii_lowercase().contains("invalid value") => {
            bad_request(body)
        }
        other => internal_error(other.to_string()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProjectPayload {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub repo_url: Option<String>,
    #[serde(default)]
    pub default_branch: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncThreadPayload {
    pub id: String,
    pub project_id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub status: String,
    #[serde(default)]
    pub parent_thread_id: Option<String>,
    #[serde(default)]
    pub sandbox_thread_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncEventItem {
    pub thread_id: String,
    pub sequence: u64,
    pub kind: String,
    #[serde(default)]
    pub payload_json: Option<String>,
    #[serde(default)]
    pub payload: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum SyncEventPayload {
    Batch { events: Vec<SyncEventItem> },
    Single(SyncEventItem),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncEnvironmentPayload {
    pub id: String,
    pub project_id: String,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub branch_name: Option<String>,
    #[serde(default)]
    pub is_worktree: bool,
    #[serde(default)]
    pub owner_thread_id: Option<String>,
    pub status: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncQueuedMessagePayload {
    pub id: String,
    pub thread_id: String,
    pub content: String,
    #[serde(default)]
    pub sender_thread_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub sort_key: String,
    #[serde(default)]
    pub send_at_ms: Option<i64>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub waiting_on: Option<String>,
    #[serde(default)]
    pub claim_token: Option<String>,
    #[serde(default)]
    pub claimed_at_ms: Option<i64>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncInteractionPayload {
    pub id: String,
    pub thread_id: String,
    #[serde(default)]
    pub origin_kind: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub plugin_id: Option<String>,
    #[serde(default)]
    pub payload_json: Option<String>,
    #[serde(default)]
    pub payload: Option<Value>,
    pub status: String,
    #[serde(default)]
    pub resolution: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncCommandPayload {
    pub id: String,
    pub thread_id: String,
    pub command: String,
    #[serde(default)]
    pub input_json: Option<String>,
    #[serde(default)]
    pub input: Option<Value>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsolidateBatchPayload {
    #[serde(default)]
    pub projects: Vec<SyncProjectPayload>,
    #[serde(default)]
    pub environments: Vec<SyncEnvironmentPayload>,
    #[serde(default)]
    pub threads: Vec<SyncThreadPayload>,
    #[serde(default)]
    pub events: Vec<SyncEventItem>,
    #[serde(default)]
    pub queued_messages: Vec<SyncQueuedMessagePayload>,
    #[serde(default)]
    pub interactions: Vec<SyncInteractionPayload>,
    #[serde(default)]
    pub commands: Vec<SyncCommandPayload>,
}

fn parse_queued_state(body: &SyncQueuedMessagePayload) -> Result<QueuedMessageState, StateError> {
    if let Some(raw) = body.state.as_deref() {
        let state = match raw.trim().to_ascii_lowercase().as_str() {
            "waiting" | "queued" => {
                QueuedMessageState::Waiting(body.waiting_on.clone().filter(|s| !s.trim().is_empty()))
            }
            "claimed" => QueuedMessageState::Claimed(ClaimedMessage {
                claim_token: body.claim_token.clone().unwrap_or_default(),
                claimed_at_ms: body.claimed_at_ms.unwrap_or_else(now_ms),
            }),
            "dispatched" | "sent" => QueuedMessageState::Dispatched,
            "cancelled" | "canceled" => QueuedMessageState::Cancelled(
                body.reason
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "cancelled".to_owned()),
            ),
            "failed" | "error" => QueuedMessageState::Failed(
                body.reason
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "drain_failed".to_owned()),
            ),
            other => {
                return Err(StateError::InvalidValue {
                    field: "queued_message_state",
                    reason: format!("unknown queued message state {other:?}"),
                });
            }
        };
        state.validate()?;
        return Ok(state);
    }

    if let Some(tok) = body
        .claim_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(QueuedMessageState::Claimed(ClaimedMessage {
            claim_token: tok.to_owned(),
            claimed_at_ms: body.claimed_at_ms.unwrap_or_else(now_ms),
        }));
    }
    if let Some(reason) = body
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok(QueuedMessageState::Failed(reason.to_owned()));
    }
    Ok(QueuedMessageState::Waiting(
        body.waiting_on.clone().filter(|s| !s.trim().is_empty()),
    ))
}

fn build_env_record(body: &SyncEnvironmentPayload, now: i64) -> Result<EnvironmentRowRecord, String> {
    if body.id.trim().is_empty() || body.project_id.trim().is_empty() {
        return Err("id and projectId are required.".to_owned());
    }
    let lifecycle = EnvironmentLifecycle::parse_parts(
        &body.status,
        body.path.as_deref(),
        body.reason.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    Ok(EnvironmentRowRecord {
        id: body.id.trim().to_owned(),
        project_id: body.project_id.trim().to_owned(),
        host_id: body
            .host_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("host_local")
            .to_owned(),
        name: body.name.clone().filter(|s| !s.trim().is_empty()),
        branch_name: body.branch_name.clone().filter(|s| !s.trim().is_empty()),
        is_worktree: body.is_worktree,
        owner_thread_id: body.owner_thread_id.clone().filter(|s| !s.trim().is_empty()),
        lifecycle,
        created_at_ms: now,
        updated_at_ms: now,
    })
}

fn build_queued_record(
    body: &SyncQueuedMessagePayload,
    now: i64,
) -> Result<QueuedMessageRecord, String> {
    if body.id.trim().is_empty()
        || body.thread_id.trim().is_empty()
        || body.sort_key.trim().is_empty()
    {
        return Err("id, threadId, and sortKey are required.".to_owned());
    }
    let state = parse_queued_state(body).map_err(|e| e.to_string())?;
    Ok(QueuedMessageRecord {
        id: body.id.trim().to_owned(),
        thread_id: body.thread_id.trim().to_owned(),
        content: body.content.clone(),
        sender_thread_id: body
            .sender_thread_id
            .clone()
            .filter(|s| !s.trim().is_empty()),
        model: body.model.clone().unwrap_or_default(),
        sort_key: body.sort_key.trim().to_owned(),
        send_at_ms: body.send_at_ms,
        state,
        created_at_ms: now,
        updated_at_ms: now,
    })
}

fn build_interaction_record(
    body: &SyncInteractionPayload,
    now: i64,
) -> Result<PendingInteractionRecord, String> {
    if body.id.trim().is_empty() || body.thread_id.trim().is_empty() {
        return Err("id and threadId are required.".to_owned());
    }
    let state = InteractionState::parse_parts(
        &body.status,
        body.resolution.as_deref(),
        body.reason.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let payload_json = match &body.payload_json {
        Some(raw) => raw.clone(),
        None => body
            .payload
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_else(|| "{}".to_owned()),
    };
    Ok(PendingInteractionRecord {
        id: body.id.trim().to_owned(),
        thread_id: body.thread_id.trim().to_owned(),
        origin_kind: body
            .origin_kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("provider")
            .to_owned(),
        provider_id: body.provider_id.clone().filter(|s| !s.trim().is_empty()),
        plugin_id: body.plugin_id.clone().filter(|s| !s.trim().is_empty()),
        payload_json,
        state,
        expires_at_ms: body.expires_at_ms,
        created_at_ms: now,
        updated_at_ms: now,
    })
}

fn build_command_record(body: &SyncCommandPayload, now: i64) -> Result<CloudCommandRecord, String> {
    if body.id.trim().is_empty() || body.thread_id.trim().is_empty() {
        return Err("id and threadId are required.".to_owned());
    }
    let kind = CloudCommandKind::parse(&body.command).map_err(|e| e.to_string())?;
    let state = CloudCommandState::parse_parts(
        body.state.as_deref().unwrap_or("sending"),
        body.reason.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let input_json = match &body.input_json {
        Some(raw) => raw.clone(),
        None => body
            .input
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_else(|| "{}".to_owned()),
    };
    Ok(CloudCommandRecord {
        id: body.id.trim().to_owned(),
        thread_id: body.thread_id.trim().to_owned(),
        kind,
        input_json,
        state,
        created_at_ms: now,
        updated_at_ms: now,
    })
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
    (StatusCode::OK, Json(json!({ "ok": true, "synced": synced }))).into_response()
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

pub async fn handle_consolidate_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(batch): Json<ConsolidateBatchPayload>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let now = now_ms();
    let mut synced_projects = 0usize;
    let mut synced_environments = 0usize;
    let mut synced_threads = 0usize;
    let mut synced_events = 0usize;
    let mut synced_queued = 0usize;
    let mut synced_interactions = 0usize;
    let mut synced_commands = 0usize;
    let mut warnings: Vec<String> = Vec::new();

    for p in &batch.projects {
        if p.id.trim().is_empty() || p.name.trim().is_empty() {
            warnings.push(format!("project skipped (missing id/name): {:?}", p.id));
            continue;
        }
        let rec = ProjectRecord {
            id: p.id.trim().to_owned(),
            name: p.name.trim().to_owned(),
            repo_url: p.repo_url.clone().filter(|s| !s.trim().is_empty()),
            default_branch: p.default_branch.clone().filter(|s| !s.trim().is_empty()),
            created_at_ms: now,
            updated_at_ms: now,
        };
        match state.store.upsert_project(rec).await {
            Ok(()) => synced_projects += 1,
            Err(err) => warnings.push(format!("project {}: {err}", p.id)),
        }
    }

    for env in &batch.environments {
        match build_env_record(env, now) {
            Ok(rec) => match state.store.upsert_environment(rec).await {
                Ok(()) => synced_environments += 1,
                Err(err) => warnings.push(format!("environment {}: {err}", env.id)),
            },
            Err(err) => warnings.push(format!("environment {}: {err}", env.id)),
        }
    }

    for t in &batch.threads {
        if t.id.trim().is_empty() || t.project_id.trim().is_empty() {
            warnings.push(format!("thread skipped (missing id/projectId): {:?}", t.id));
            continue;
        }
        match ThreadLifecycleState::parse(&t.status) {
            Ok(status) => {
                let rec = ThreadRowRecord {
                    id: t.id.trim().to_owned(),
                    project_id: t.project_id.trim().to_owned(),
                    title: t.title.clone().filter(|s| !s.trim().is_empty()),
                    status,
                    parent_thread_id: t.parent_thread_id.clone().filter(|s| !s.trim().is_empty()),
                    sandbox_thread_id: t.sandbox_thread_id.clone().filter(|s| !s.trim().is_empty()),
                    created_at_ms: now,
                    updated_at_ms: now,
                };
                match state.store.upsert_thread_row(rec).await {
                    Ok(()) => synced_threads += 1,
                    Err(err) => warnings.push(format!("thread {}: {err}", t.id)),
                }
            }
            Err(err) => warnings.push(format!("thread {}: {err}", t.id)),
        }
    }

    for ev in &batch.events {
        if ev.thread_id.trim().is_empty() || ev.kind.trim().is_empty() {
            warnings.push(format!("event skipped (missing threadId/kind) seq={}", ev.sequence));
            continue;
        }
        let payload_json = match &ev.payload_json {
            Some(raw) => raw.clone(),
            None => ev
                .payload
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_else(|| "{}".to_owned()),
        };
        match state
            .store
            .append_thread_event(ev.thread_id.trim(), ev.sequence, ev.kind.trim(), &payload_json)
            .await
        {
            Ok(()) => synced_events += 1,
            Err(err) => warnings.push(format!("event {}#{}: {err}", ev.thread_id, ev.sequence)),
        }
    }

    for msg in &batch.queued_messages {
        match build_queued_record(msg, now) {
            Ok(rec) => match state.store.upsert_queued_message(rec).await {
                Ok(()) => synced_queued += 1,
                Err(err) => warnings.push(format!("queued_message {}: {err}", msg.id)),
            },
            Err(err) => warnings.push(format!("queued_message {}: {err}", msg.id)),
        }
    }

    for intr in &batch.interactions {
        match build_interaction_record(intr, now) {
            Ok(rec) => match state.store.upsert_interaction(rec).await {
                Ok(()) => synced_interactions += 1,
                Err(err) => warnings.push(format!("interaction {}: {err}", intr.id)),
            },
            Err(err) => warnings.push(format!("interaction {}: {err}", intr.id)),
        }
    }

    for cmd in &batch.commands {
        match build_command_record(cmd, now) {
            Ok(rec) => match state.store.upsert_cloud_command(rec).await {
                Ok(()) => synced_commands += 1,
                Err(err) => warnings.push(format!("command {}: {err}", cmd.id)),
            },
            Err(err) => warnings.push(format!("command {}: {err}", cmd.id)),
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "consolidationPhase": "2A",
            "synced": {
                "projects": synced_projects,
                "environments": synced_environments,
                "threads": synced_threads,
                "events": synced_events,
                "queuedMessages": synced_queued,
                "interactions": synced_interactions,
                "commands": synced_commands
            },
            "warnings": warnings
        })),
    )
        .into_response()
}

pub async fn handle_snapshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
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
        Ok(events) => (StatusCode::OK, Json(json!({ "ok": true, "events": events }))).into_response(),
        Err(err) => internal_error(err.to_string()),
    }
}
