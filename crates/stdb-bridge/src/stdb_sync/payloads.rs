use crate::stdb_client::{
    CloudCommandRecord, EnvironmentRowRecord, PendingInteractionRecord, QueuedMessageRecord, now_ms,
};
use cloudroom_selfhost_protocol::{
    ClaimedMessage, CloudCommandKind, CloudCommandState, EnvironmentLifecycle, InteractionState,
    QueuedMessageState, StateError,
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

fn parse_queued_state(body: &SyncQueuedMessagePayload) -> Result<QueuedMessageState, StateError> {
    if let Some(raw) = body.state.as_deref() {
        let state = match raw.trim().to_ascii_lowercase().as_str() {
            "waiting" | "queued" => QueuedMessageState::Waiting(
                body.waiting_on.clone().filter(|s| !s.trim().is_empty()),
            ),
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
        owner_thread_id: body
            .owner_thread_id
            .clone()
            .filter(|s| !s.trim().is_empty()),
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
