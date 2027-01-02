use crate::stdb_client::{
    CloudCommandRecord, EnvironmentRowRecord, PendingInteractionRecord, ProjectRecord,
    QueuedMessageRecord, ThreadRowRecord,
};
use cloudroom_host_state::now_ms;
use cloudroom_selfhost_protocol::{
    ClaimedMessage, CloudCommandKind, CloudCommandState, EnvironmentLifecycle, InteractionState,
    QueuedMessageState, StateError, ThreadLifecycleState,
};
use serde::Deserialize;
use serde_json::Value;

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

pub(super) struct PreparedEvent {
    pub thread_id: String,
    pub sequence: u64,
    pub kind: String,
    pub payload_json: String,
}

fn non_empty_opt(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
}

fn trimmed_or(value: &Option<String>, default: &str) -> String {
    value
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .to_owned()
}

fn resolve_json_string(raw: Option<&str>, fallback: Option<&Value>) -> String {
    match raw {
        Some(text) => text.to_owned(),
        None => fallback
            .map(Value::to_string)
            .unwrap_or_else(|| "{}".to_owned()),
    }
}

fn parse_queued_state(body: &SyncQueuedMessagePayload) -> Result<QueuedMessageState, StateError> {
    if let Some(raw) = body.state.as_deref() {
        let state = match raw.trim().to_ascii_lowercase().as_str() {
            "waiting" | "queued" => QueuedMessageState::Waiting(non_empty_opt(&body.waiting_on)),
            "claimed" => QueuedMessageState::Claimed(ClaimedMessage {
                claim_token: body.claim_token.clone().unwrap_or_default(),
                claimed_at_ms: body.claimed_at_ms.unwrap_or_else(now_ms),
            }),
            "dispatched" | "sent" => QueuedMessageState::Dispatched,
            "cancelled" | "canceled" => QueuedMessageState::Cancelled(
                non_empty_opt(&body.reason).unwrap_or_else(|| "cancelled".to_owned()),
            ),
            "failed" | "error" => QueuedMessageState::Failed(
                non_empty_opt(&body.reason).unwrap_or_else(|| "drain_failed".to_owned()),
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
    Ok(QueuedMessageState::Waiting(non_empty_opt(&body.waiting_on)))
}

pub(super) fn build_project_record(
    body: &SyncProjectPayload,
    now: i64,
) -> Result<ProjectRecord, String> {
    if body.id.trim().is_empty() || body.name.trim().is_empty() {
        return Err("id and name are required.".to_owned());
    }
    Ok(ProjectRecord {
        id: body.id.trim().to_owned(),
        name: body.name.trim().to_owned(),
        repo_url: non_empty_opt(&body.repo_url),
        default_branch: non_empty_opt(&body.default_branch),
        created_at_ms: now,
        updated_at_ms: now,
    })
}

pub(super) fn build_thread_record(
    body: &SyncThreadPayload,
    now: i64,
) -> Result<ThreadRowRecord, String> {
    if body.id.trim().is_empty() || body.project_id.trim().is_empty() {
        return Err("id and projectId are required.".to_owned());
    }
    let status = ThreadLifecycleState::parse(&body.status).map_err(|e| e.to_string())?;
    Ok(ThreadRowRecord {
        id: body.id.trim().to_owned(),
        project_id: body.project_id.trim().to_owned(),
        title: non_empty_opt(&body.title),
        status,
        parent_thread_id: non_empty_opt(&body.parent_thread_id),
        sandbox_thread_id: non_empty_opt(&body.sandbox_thread_id),
        created_at_ms: now,
        updated_at_ms: now,
    })
}

pub(super) fn build_event_record(item: &SyncEventItem) -> Result<PreparedEvent, String> {
    if item.thread_id.trim().is_empty() || item.kind.trim().is_empty() {
        return Err("threadId and kind are required on every event.".to_owned());
    }
    Ok(PreparedEvent {
        thread_id: item.thread_id.trim().to_owned(),
        sequence: item.sequence,
        kind: item.kind.trim().to_owned(),
        payload_json: resolve_json_string(item.payload_json.as_deref(), item.payload.as_ref()),
    })
}

pub(super) fn build_env_record(
    body: &SyncEnvironmentPayload,
    now: i64,
) -> Result<EnvironmentRowRecord, String> {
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
        host_id: trimmed_or(&body.host_id, "host_local"),
        name: non_empty_opt(&body.name),
        branch_name: non_empty_opt(&body.branch_name),
        is_worktree: body.is_worktree,
        owner_thread_id: non_empty_opt(&body.owner_thread_id),
        lifecycle,
        created_at_ms: now,
        updated_at_ms: now,
    })
}

pub(super) fn build_queued_record(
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
        sender_thread_id: non_empty_opt(&body.sender_thread_id),
        model: body.model.clone().unwrap_or_default(),
        sort_key: body.sort_key.trim().to_owned(),
        send_at_ms: body.send_at_ms,
        state,
        created_at_ms: now,
        updated_at_ms: now,
    })
}

pub(super) fn build_interaction_record(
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
    Ok(PendingInteractionRecord {
        id: body.id.trim().to_owned(),
        thread_id: body.thread_id.trim().to_owned(),
        origin_kind: trimmed_or(&body.origin_kind, "provider"),
        provider_id: non_empty_opt(&body.provider_id),
        plugin_id: non_empty_opt(&body.plugin_id),
        payload_json: resolve_json_string(body.payload_json.as_deref(), body.payload.as_ref()),
        state,
        expires_at_ms: body.expires_at_ms,
        created_at_ms: now,
        updated_at_ms: now,
    })
}

pub(super) fn build_command_record(
    body: &SyncCommandPayload,
    now: i64,
) -> Result<CloudCommandRecord, String> {
    if body.id.trim().is_empty() || body.thread_id.trim().is_empty() {
        return Err("id and threadId are required.".to_owned());
    }
    let kind = CloudCommandKind::parse(&body.command).map_err(|e| e.to_string())?;
    let state = CloudCommandState::parse_parts(
        body.state.as_deref().unwrap_or("sending"),
        body.reason.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    Ok(CloudCommandRecord {
        id: body.id.trim().to_owned(),
        thread_id: body.thread_id.trim().to_owned(),
        kind,
        input_json: resolve_json_string(body.input_json.as_deref(), body.input.as_ref()),
        state,
        created_at_ms: now,
        updated_at_ms: now,
    })
}
