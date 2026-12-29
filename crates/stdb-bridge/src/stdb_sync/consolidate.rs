use super::payloads::{
    SyncCommandPayload, SyncEnvironmentPayload, SyncEventItem, SyncInteractionPayload,
    SyncProjectPayload, SyncQueuedMessagePayload, SyncThreadPayload, build_command_record,
    build_env_record, build_interaction_record, build_queued_record,
};
use super::unauthorized;
use crate::AppState;
use crate::auth::authenticate_desktop;
use crate::stdb_client::{ProjectRecord, ThreadRowRecord, now_ms};
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use cloudroom_selfhost_protocol::ThreadLifecycleState;
use http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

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
            warnings.push(format!(
                "event skipped (missing threadId/kind) seq={}",
                ev.sequence
            ));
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
            .append_thread_event(
                ev.thread_id.trim(),
                ev.sequence,
                ev.kind.trim(),
                &payload_json,
            )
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
