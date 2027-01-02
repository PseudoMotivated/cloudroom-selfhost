use super::payloads::{
    SyncCommandPayload, SyncEnvironmentPayload, SyncEventItem, SyncInteractionPayload,
    SyncProjectPayload, SyncQueuedMessagePayload, SyncThreadPayload, build_command_record,
    build_env_record, build_event_record, build_interaction_record, build_project_record,
    build_queued_record, build_thread_record,
};
use super::{parse_json_body, unauthorized};
use crate::AppState;
use crate::auth::authenticate_desktop;
use crate::stdb_client::StoreError;
use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::response::{IntoResponse, Response};
use cloudroom_host_state::now_ms;
use http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsolidateBatchPayload {
    #[serde(default)]
    pub projects: Vec<Value>,
    #[serde(default)]
    pub environments: Vec<Value>,
    #[serde(default)]
    pub threads: Vec<Value>,
    #[serde(default)]
    pub events: Vec<Value>,
    #[serde(default)]
    pub queued_messages: Vec<Value>,
    #[serde(default)]
    pub interactions: Vec<Value>,
    #[serde(default)]
    pub commands: Vec<Value>,
}

fn item_label(kind: &str, index: usize, raw: &Value) -> String {
    if let Some(id) = raw
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return format!("{kind} {id}");
    }
    if let (Some(tid), Some(seq)) = (
        raw.get("threadId")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty()),
        raw.get("sequence").and_then(Value::as_u64),
    ) {
        return format!("{kind} {tid}#{seq}");
    }
    format!("{kind}[{index}]")
}

fn decode_item<T, R>(
    kind: &str,
    index: usize,
    raw: Value,
    build: impl FnOnce(&T) -> Result<R, String>,
    warnings: &mut Vec<String>,
) -> Option<(String, R)>
where
    T: DeserializeOwned,
{
    let label = item_label(kind, index, &raw);
    let payload: T = match serde_json::from_value(raw) {
        Ok(v) => v,
        Err(err) => {
            warnings.push(format!("{label} skipped (invalid payload): {err}"));
            return None;
        }
    };
    match build(&payload) {
        Ok(rec) => Some((label, rec)),
        Err(err) => {
            warnings.push(format!("{label}: {err}"));
            None
        }
    }
}

fn record_write(
    result: Result<(), StoreError>,
    label: &str,
    synced: &mut usize,
    warnings: &mut Vec<String>,
) {
    match result {
        Ok(()) => *synced += 1,
        Err(err) => warnings.push(format!("{label}: {err}")),
    }
}

pub async fn handle_consolidate_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<ConsolidateBatchPayload>, JsonRejection>,
) -> Response {
    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return unauthorized();
    };
    let batch = match parse_json_body(body) {
        Ok(payload) => payload,
        Err(resp) => return resp,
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

    for (idx, raw) in batch.projects.into_iter().enumerate() {
        if let Some((label, rec)) = decode_item::<SyncProjectPayload, _>(
            "project",
            idx,
            raw,
            |p| build_project_record(p, now),
            &mut warnings,
        ) {
            record_write(
                state.store.upsert_project(rec).await,
                &label,
                &mut synced_projects,
                &mut warnings,
            );
        }
    }

    for (idx, raw) in batch.environments.into_iter().enumerate() {
        if let Some((label, rec)) = decode_item::<SyncEnvironmentPayload, _>(
            "environment",
            idx,
            raw,
            |env| build_env_record(env, now),
            &mut warnings,
        ) {
            record_write(
                state.store.upsert_environment(rec).await,
                &label,
                &mut synced_environments,
                &mut warnings,
            );
        }
    }

    for (idx, raw) in batch.threads.into_iter().enumerate() {
        if let Some((label, rec)) = decode_item::<SyncThreadPayload, _>(
            "thread",
            idx,
            raw,
            |t| build_thread_record(t, now),
            &mut warnings,
        ) {
            record_write(
                state.store.upsert_thread_row(rec).await,
                &label,
                &mut synced_threads,
                &mut warnings,
            );
        }
    }

    for (idx, raw) in batch.events.into_iter().enumerate() {
        if let Some((label, event)) =
            decode_item::<SyncEventItem, _>("event", idx, raw, build_event_record, &mut warnings)
        {
            record_write(
                state
                    .store
                    .append_thread_event(
                        &event.thread_id,
                        event.sequence,
                        &event.kind,
                        &event.payload_json,
                    )
                    .await,
                &label,
                &mut synced_events,
                &mut warnings,
            );
        }
    }

    for (idx, raw) in batch.queued_messages.into_iter().enumerate() {
        if let Some((label, rec)) = decode_item::<SyncQueuedMessagePayload, _>(
            "queued_message",
            idx,
            raw,
            |msg| build_queued_record(msg, now),
            &mut warnings,
        ) {
            record_write(
                state.store.upsert_queued_message(rec).await,
                &label,
                &mut synced_queued,
                &mut warnings,
            );
        }
    }

    for (idx, raw) in batch.interactions.into_iter().enumerate() {
        if let Some((label, rec)) = decode_item::<SyncInteractionPayload, _>(
            "interaction",
            idx,
            raw,
            |intr| build_interaction_record(intr, now),
            &mut warnings,
        ) {
            record_write(
                state.store.upsert_interaction(rec).await,
                &label,
                &mut synced_interactions,
                &mut warnings,
            );
        }
    }

    for (idx, raw) in batch.commands.into_iter().enumerate() {
        if let Some((label, rec)) = decode_item::<SyncCommandPayload, _>(
            "command",
            idx,
            raw,
            |cmd| build_command_record(cmd, now),
            &mut warnings,
        ) {
            record_write(
                state.store.upsert_cloud_command(rec).await,
                &label,
                &mut synced_commands,
                &mut warnings,
            );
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
