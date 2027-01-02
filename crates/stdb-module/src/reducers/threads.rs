use cloudroom_selfhost_protocol::{
    CloudCommandKind, CloudCommandState, EnvironmentLifecycle, InteractionState, QueuedMessageState,
    ThreadLifecycleState, validate_json_value,
};
use spacetimedb::{ReducerContext, Table};

use super::{map_err, timestamp_to_ms, validate_non_empty};
use crate::tables::{
    CloudCommandRow, EnvironmentRow, PendingInteractionRow, Project, QueuedMessageRow, ThreadEvent,
    ThreadRow, cloud_command, environment_row, pending_interaction, project, queued_message,
    thread_event, thread_row,
};

#[spacetimedb::reducer]
pub fn upsert_project(
    ctx: &ReducerContext,
    id: String,
    name: String,
    repo_url: Option<String>,
    default_branch: Option<String>,
) -> Result<(), String> {
    validate_non_empty("id", &id).map_err(map_err)?;
    validate_non_empty("name", &name).map_err(map_err)?;

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.project().id().find(&id) {
        ctx.db.project().id().update(Project {
            id,
            name,
            repo_url,
            default_branch,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.project().insert(Project {
            id,
            name,
            repo_url,
            default_branch,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn upsert_thread_row(
    ctx: &ReducerContext,
    id: String,
    project_id: String,
    title: Option<String>,
    status: ThreadLifecycleState,
    parent_thread_id: Option<String>,
    sandbox_thread_id: Option<String>,
) -> Result<(), String> {
    validate_non_empty("id", &id).map_err(map_err)?;
    validate_non_empty("project_id", &project_id).map_err(map_err)?;

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.thread_row().id().find(&id) {
        let next_status = existing.status.transition(status).map_err(map_err)?;
        ctx.db.thread_row().id().update(ThreadRow {
            id,
            project_id,
            title,
            status: next_status,
            parent_thread_id,
            sandbox_thread_id,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.thread_row().insert(ThreadRow {
            id,
            project_id,
            title,
            status,
            parent_thread_id,
            sandbox_thread_id,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn append_thread_event(
    ctx: &ReducerContext,
    thread_id: String,
    sequence: u64,
    kind: String,
    payload_json: String,
) -> Result<(), String> {
    validate_non_empty("thread_id", &thread_id).map_err(map_err)?;
    validate_non_empty("kind", &kind).map_err(map_err)?;
    validate_json_value("payload_json", &payload_json).map_err(map_err)?;

    let already_exists = ctx
        .db
        .thread_event()
        .thread_id()
        .filter(&thread_id)
        .any(|existing| existing.sequence == sequence);
    if already_exists {
        return Ok(());
    }

    ctx.db.thread_event().insert(ThreadEvent {
        id: 0,
        thread_id,
        sequence,
        kind,
        payload_json,
        created_at_ms: timestamp_to_ms(ctx.timestamp),
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[spacetimedb::reducer]
pub fn upsert_environment(
    ctx: &ReducerContext,
    id: String,
    project_id: String,
    host_id: String,
    name: Option<String>,
    branch_name: Option<String>,
    is_worktree: bool,
    owner_thread_id: Option<String>,
    lifecycle: EnvironmentLifecycle,
) -> Result<(), String> {
    validate_non_empty("id", &id).map_err(map_err)?;
    validate_non_empty("project_id", &project_id).map_err(map_err)?;
    validate_non_empty("host_id", &host_id).map_err(map_err)?;
    lifecycle.validate().map_err(map_err)?;

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.environment_row().id().find(&id) {
        let next = existing.lifecycle.transition(lifecycle).map_err(map_err)?;
        ctx.db.environment_row().id().update(EnvironmentRow {
            id,
            project_id,
            host_id,
            name,
            branch_name,
            is_worktree,
            owner_thread_id,
            lifecycle: next,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.environment_row().insert(EnvironmentRow {
            id,
            project_id,
            host_id,
            name,
            branch_name,
            is_worktree,
            owner_thread_id,
            lifecycle,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[spacetimedb::reducer]
pub fn upsert_queued_message(
    ctx: &ReducerContext,
    id: String,
    thread_id: String,
    content: String,
    sender_thread_id: Option<String>,
    model: String,
    sort_key: String,
    send_at_ms: Option<i64>,
    state: QueuedMessageState,
) -> Result<(), String> {
    validate_non_empty("id", &id).map_err(map_err)?;
    validate_non_empty("thread_id", &thread_id).map_err(map_err)?;
    validate_non_empty("sort_key", &sort_key).map_err(map_err)?;
    state.validate().map_err(map_err)?;

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.queued_message().id().find(&id) {
        let next = existing.state.transition(state).map_err(map_err)?;
        ctx.db.queued_message().id().update(QueuedMessageRow {
            id,
            thread_id,
            content,
            sender_thread_id,
            model,
            sort_key,
            send_at_ms,
            state: next,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.queued_message().insert(QueuedMessageRow {
            id,
            thread_id,
            content,
            sender_thread_id,
            model,
            sort_key,
            send_at_ms,
            state,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[spacetimedb::reducer]
pub fn upsert_interaction(
    ctx: &ReducerContext,
    id: String,
    thread_id: String,
    origin_kind: String,
    provider_id: Option<String>,
    plugin_id: Option<String>,
    payload_json: String,
    state: InteractionState,
    expires_at_ms: Option<i64>,
) -> Result<(), String> {
    validate_non_empty("id", &id).map_err(map_err)?;
    validate_non_empty("thread_id", &thread_id).map_err(map_err)?;
    validate_non_empty("origin_kind", &origin_kind).map_err(map_err)?;
    validate_json_value("payload_json", &payload_json).map_err(map_err)?;
    state.validate().map_err(map_err)?;

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.pending_interaction().id().find(&id) {
        let next = existing.state.transition(state).map_err(map_err)?;
        ctx.db.pending_interaction().id().update(PendingInteractionRow {
            id,
            thread_id,
            origin_kind,
            provider_id,
            plugin_id,
            payload_json,
            state: next,
            expires_at_ms,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.pending_interaction().insert(PendingInteractionRow {
            id,
            thread_id,
            origin_kind,
            provider_id,
            plugin_id,
            payload_json,
            state,
            expires_at_ms,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn upsert_cloud_command(
    ctx: &ReducerContext,
    id: String,
    thread_id: String,
    kind: CloudCommandKind,
    input_json: String,
    state: CloudCommandState,
) -> Result<(), String> {
    validate_non_empty("id", &id).map_err(map_err)?;
    validate_non_empty("thread_id", &thread_id).map_err(map_err)?;
    validate_json_value("input_json", &input_json).map_err(map_err)?;
    state.validate().map_err(map_err)?;

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.cloud_command().id().find(&id) {
        let next = existing.state.transition(state).map_err(map_err)?;
        ctx.db.cloud_command().id().update(CloudCommandRow {
            id,
            thread_id,
            kind,
            input_json,
            state: next,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.cloud_command().insert(CloudCommandRow {
            id,
            thread_id,
            kind,
            input_json,
            state,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    Ok(())
}
