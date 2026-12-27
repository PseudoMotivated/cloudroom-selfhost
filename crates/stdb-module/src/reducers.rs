use cloudroom_selfhost_protocol::{
    CloudCommandKind, CloudCommandState, DesiredSandboxState, EnvironmentLifecycle,
    InteractionState, LoopMode, LoopRunState, QueuedMessageState, RelayAction, RelayDeliveryState,
    SandboxLifecycle, SandboxPort, ThreadLifecycleState, validate_env_key, validate_env_value,
    validate_non_empty,
};
use spacetimedb::{ReducerContext, ScheduleAt, Table, TimeDuration, Timestamp};

use crate::tables::{
    AutomationLoop, CloudCommandRow, ConfigEntry, DiagnosticLog, EnvSecret, EnvironmentRow,
    HistoryChunk, LoginEntry, LoopRunOutbox, LoopSchedule, PendingInteractionRow, Project,
    QueuedMessageRow, RelayMessage, Sandbox, ThreadEvent, ThreadRow, automation_loop,
    cloud_command, config_entry, diagnostic_log, env_secret, environment_row, history_chunk,
    login_entry, loop_run_outbox, loop_schedule, pending_interaction, project, queued_message,
    relay_message, sandbox, thread_event, thread_row,
};

pub fn timestamp_to_ms(ts: Timestamp) -> i64 {
    ts.to_micros_since_unix_epoch().div_euclid(1_000)
}

pub fn next_schedule_at(now: Timestamp, interval_secs: u64) -> Result<ScheduleAt, String> {
    if interval_secs == 0 {
        return Err("interval_secs must be greater than 0 to schedule a loop".into());
    }
    let micros = interval_secs
        .checked_mul(1_000_000)
        .and_then(|m| i64::try_from(m).ok())
        .ok_or_else(|| format!("interval_secs overflow: {interval_secs}"))?;
    let duration = TimeDuration::from_micros(micros);
    let next_ts = now
        .checked_add(duration)
        .ok_or_else(|| "scheduled timestamp overflow".to_string())?;
    Ok(ScheduleAt::Time(next_ts))
}

fn map_err(err: impl std::fmt::Display) -> String {
    err.to_string()
}

pub(crate) fn seed_config_if_missing(
    ctx: &ReducerContext,
    key: &str,
    value_json: &str,
    now_ms: i64,
) {
    if ctx.db.config_entry().key().find(&key.to_string()).is_none() {
        ctx.db.config_entry().insert(ConfigEntry {
            key: key.to_string(),
            value_json: value_json.to_string(),
            updated_at_ms: now_ms,
        });
    }
}

fn clear_loop_schedules(ctx: &ReducerContext, loop_id: &str) {
    let ids: Vec<u64> = ctx
        .db
        .loop_schedule()
        .loop_id()
        .filter(&loop_id.to_string())
        .map(|row| row.scheduled_id)
        .collect();
    for scheduled_id in ids {
        ctx.db.loop_schedule().scheduled_id().delete(&scheduled_id);
    }
}

// ---------------------------------------------------------------------------
// Config / Secrets / Logins
// ---------------------------------------------------------------------------

#[spacetimedb::reducer]
pub fn set_config(
    ctx: &ReducerContext,
    key: String,
    value_json: String,
) -> Result<(), String> {
    validate_non_empty("key", &key).map_err(map_err)?;
    let now_ms = timestamp_to_ms(ctx.timestamp);
    let row = ConfigEntry {
        key: key.clone(),
        value_json,
        updated_at_ms: now_ms,
    };
    if ctx.db.config_entry().key().find(&key).is_some() {
        ctx.db.config_entry().key().update(row);
    } else {
        ctx.db.config_entry().insert(row);
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn set_env_secret(
    ctx: &ReducerContext,
    key: String,
    value: String,
) -> Result<(), String> {
    validate_env_key(&key).map_err(map_err)?;
    validate_env_value(&value).map_err(map_err)?;
    let now_ms = timestamp_to_ms(ctx.timestamp);
    let row = EnvSecret {
        key: key.clone(),
        value,
        updated_at_ms: now_ms,
    };
    if ctx.db.env_secret().key().find(&key).is_some() {
        ctx.db.env_secret().key().update(row);
    } else {
        ctx.db.env_secret().insert(row);
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_env_secret(ctx: &ReducerContext, key: String) -> Result<(), String> {
    validate_non_empty("key", &key).map_err(map_err)?;
    ctx.db.env_secret().key().delete(&key);
    Ok(())
}

#[spacetimedb::reducer]
pub fn set_login(
    ctx: &ReducerContext,
    name: String,
    payload_json: String,
) -> Result<(), String> {
    validate_non_empty("name", &name).map_err(map_err)?;
    let now_ms = timestamp_to_ms(ctx.timestamp);
    let row = LoginEntry {
        name: name.clone(),
        payload_json,
        updated_at_ms: now_ms,
    };
    if ctx.db.login_entry().name().find(&name).is_some() {
        ctx.db.login_entry().name().update(row);
    } else {
        ctx.db.login_entry().insert(row);
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_login(ctx: &ReducerContext, name: String) -> Result<(), String> {
    validate_non_empty("name", &name).map_err(map_err)?;
    ctx.db.login_entry().name().delete(&name);
    Ok(())
}

// ---------------------------------------------------------------------------
// Sandboxes (explicit SandboxLifecycle state machine)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
#[spacetimedb::reducer]
pub fn upsert_sandbox(
    ctx: &ReducerContext,
    thread_id: String,
    sandbox_name: String,
    store_id: String,
    core_port: u16,
    core_url: String,
    core_token: String,
    parent_thread_id: Option<String>,
    environment_id: Option<String>,
    secrets_json: Option<String>,
    allow_mac: bool,
    gpu_attached: bool,
    desired_state: DesiredSandboxState,
    lifecycle: SandboxLifecycle,
    generation: u64,
) -> Result<(), String> {
    validate_non_empty("thread_id", &thread_id).map_err(map_err)?;
    validate_non_empty("sandbox_name", &sandbox_name).map_err(map_err)?;
    validate_non_empty("store_id", &store_id).map_err(map_err)?;
    validate_non_empty("core_url", &core_url).map_err(map_err)?;
    validate_non_empty("core_token", &core_token).map_err(map_err)?;
    let valid_port = SandboxPort::new(core_port).map_err(map_err)?.get();

    if let Some(other) = ctx.db.sandbox().sandbox_name().find(&sandbox_name)
        && other.thread_id != thread_id
    {
        return Err(format!("sandbox_name {sandbox_name:?} already belongs to another thread"));
    }
    if let Some(other) = ctx.db.sandbox().store_id().find(&store_id)
        && other.thread_id != thread_id
    {
        return Err(format!("store_id {store_id:?} already belongs to another thread"));
    }

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.sandbox().thread_id().find(&thread_id) {
        let next_lifecycle = existing.lifecycle.transition(lifecycle).map_err(map_err)?;
        ctx.db.sandbox().thread_id().update(Sandbox {
            thread_id,
            sandbox_name,
            store_id,
            core_port: valid_port,
            core_url,
            core_token,
            parent_thread_id,
            environment_id,
            secrets_json,
            allow_mac,
            gpu_attached,
            desired_state,
            lifecycle: next_lifecycle,
            generation,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.sandbox().insert(Sandbox {
            thread_id,
            sandbox_name,
            store_id,
            core_port: valid_port,
            core_url,
            core_token,
            parent_thread_id,
            environment_id,
            secrets_json,
            allow_mac,
            gpu_attached,
            desired_state,
            lifecycle,
            generation,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn update_sandbox_state(
    ctx: &ReducerContext,
    thread_id: String,
    desired_state: DesiredSandboxState,
    lifecycle: SandboxLifecycle,
) -> Result<(), String> {
    validate_non_empty("thread_id", &thread_id).map_err(map_err)?;
    let existing = ctx
        .db
        .sandbox()
        .thread_id()
        .find(&thread_id)
        .ok_or_else(|| "sandbox_not_found".to_string())?;
    let next_lifecycle = existing.lifecycle.transition(lifecycle).map_err(map_err)?;
    let now_ms = timestamp_to_ms(ctx.timestamp);
    ctx.db.sandbox().thread_id().update(Sandbox {
        desired_state,
        lifecycle: next_lifecycle,
        updated_at_ms: now_ms,
        ..existing
    });
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_sandbox(ctx: &ReducerContext, thread_id: String) -> Result<(), String> {
    validate_non_empty("thread_id", &thread_id).map_err(map_err)?;
    ctx.db.sandbox().thread_id().delete(&thread_id);
    Ok(())
}

// ---------------------------------------------------------------------------
// History chunks
// ---------------------------------------------------------------------------

#[spacetimedb::reducer]
pub fn put_history_chunk(
    ctx: &ReducerContext,
    chunk_key: String,
    store_id: String,
    session_id: String,
    first_seq: u64,
    last_seq: u64,
    gzip_bytes: Vec<u8>,
) -> Result<(), String> {
    validate_non_empty("chunk_key", &chunk_key).map_err(map_err)?;
    validate_non_empty("store_id", &store_id).map_err(map_err)?;
    validate_non_empty("session_id", &session_id).map_err(map_err)?;
    if last_seq < first_seq {
        return Err(format!("invalid chunk sequence range: {first_seq}..={last_seq}"));
    }
    if ctx.db.history_chunk().chunk_key().find(&chunk_key).is_some() {
        return Err("chunk_exists".into());
    }
    ctx.db.history_chunk().insert(HistoryChunk {
        chunk_key,
        store_id,
        session_id,
        first_seq,
        last_seq,
        gzip_bytes,
        created_at_ms: timestamp_to_ms(ctx.timestamp),
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Cross-sandbox relay (explicit RelayDeliveryState state machine)
// ---------------------------------------------------------------------------

#[spacetimedb::reducer]
pub fn enqueue_relay(
    ctx: &ReducerContext,
    from_thread_id: String,
    to_thread_id: String,
    request_id: String,
    action: RelayAction,
    payload_json: String,
) -> Result<(), String> {
    validate_non_empty("from_thread_id", &from_thread_id).map_err(map_err)?;
    validate_non_empty("to_thread_id", &to_thread_id).map_err(map_err)?;
    validate_non_empty("request_id", &request_id).map_err(map_err)?;

    ctx.db.relay_message().insert(RelayMessage {
        id: 0,
        from_thread_id,
        to_thread_id,
        request_id,
        action,
        payload_json,
        delivery: RelayDeliveryState::Pending,
        created_at_ms: timestamp_to_ms(ctx.timestamp),
    });
    Ok(())
}

#[spacetimedb::reducer]
pub fn ack_relay(
    ctx: &ReducerContext,
    id: u64,
    delivery: RelayDeliveryState,
) -> Result<(), String> {
    let existing = ctx
        .db
        .relay_message()
        .id()
        .find(&id)
        .ok_or_else(|| "relay_not_found".to_string())?;
    let next = existing.delivery.transition(delivery).map_err(map_err)?;
    ctx.db.relay_message().id().update(RelayMessage {
        delivery: next,
        ..existing
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Automation loops & native scheduling (explicit LoopMode + LoopRunState)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
#[spacetimedb::reducer]
pub fn upsert_loop(
    ctx: &ReducerContext,
    loop_id: String,
    project_id: String,
    name: String,
    schedule_json: String,
    payload_json: String,
    mode: LoopMode,
) -> Result<(), String> {
    validate_non_empty("loop_id", &loop_id).map_err(map_err)?;
    validate_non_empty("project_id", &project_id).map_err(map_err)?;
    validate_non_empty("name", &name).map_err(map_err)?;
    let mode = mode.validate().map_err(map_err)?;

    let next_schedule = match mode.active_interval_secs() {
        Some(secs) => Some(next_schedule_at(ctx.timestamp, secs)?),
        None => None,
    };

    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.automation_loop().loop_id().find(&loop_id) {
        ctx.db.automation_loop().loop_id().update(AutomationLoop {
            loop_id: loop_id.clone(),
            project_id,
            name,
            schedule_json,
            payload_json,
            mode,
            last_run_at_ms: existing.last_run_at_ms,
            created_at_ms: existing.created_at_ms,
            updated_at_ms: now_ms,
        });
    } else {
        ctx.db.automation_loop().insert(AutomationLoop {
            loop_id: loop_id.clone(),
            project_id,
            name,
            schedule_json,
            payload_json,
            mode,
            last_run_at_ms: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        });
    }

    clear_loop_schedules(ctx, &loop_id);
    if let Some(scheduled_at) = next_schedule {
        ctx.db.loop_schedule().insert(LoopSchedule {
            scheduled_id: 0,
            scheduled_at,
            loop_id,
        });
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_loop(ctx: &ReducerContext, loop_id: String) -> Result<(), String> {
    validate_non_empty("loop_id", &loop_id).map_err(map_err)?;
    clear_loop_schedules(ctx, &loop_id);
    ctx.db.automation_loop().loop_id().delete(&loop_id);
    Ok(())
}

#[spacetimedb::reducer]
pub fn run_scheduled_loop(ctx: &ReducerContext, arg: LoopSchedule) {
    let Some(loop_row) = ctx.db.automation_loop().loop_id().find(&arg.loop_id) else {
        return;
    };
    let Some(interval_secs) = loop_row.mode.active_interval_secs() else {
        return;
    };

    let now_ms = timestamp_to_ms(ctx.timestamp);
    ctx.db.loop_run_outbox().insert(LoopRunOutbox {
        id: 0,
        loop_id: arg.loop_id.clone(),
        fired_at_ms: now_ms,
        state: LoopRunState::Pending,
    });

    ctx.db.automation_loop().loop_id().update(AutomationLoop {
        last_run_at_ms: Some(now_ms),
        updated_at_ms: now_ms,
        ..loop_row
    });

    match next_schedule_at(ctx.timestamp, interval_secs) {
        Ok(scheduled_at) => {
            ctx.db.loop_schedule().insert(LoopSchedule {
                scheduled_id: 0,
                scheduled_at,
                loop_id: arg.loop_id,
            });
        }
        Err(err) => {
            log::error!("failed to reschedule loop {}: {err}", arg.loop_id);
        }
    }
}

#[spacetimedb::reducer]
pub fn ack_loop_run(
    ctx: &ReducerContext,
    id: u64,
    next_state: LoopRunState,
) -> Result<(), String> {
    let existing = ctx
        .db
        .loop_run_outbox()
        .id()
        .find(&id)
        .ok_or_else(|| "loop_run_not_found".to_string())?;
    let transitioned = existing.state.transition(next_state).map_err(map_err)?;
    ctx.db.loop_run_outbox().id().update(LoopRunOutbox {
        state: transitioned,
        ..existing
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

#[spacetimedb::reducer]
pub fn append_diagnostic(
    ctx: &ReducerContext,
    store_id: String,
    kind: String,
    payload_json: String,
) -> Result<(), String> {
    validate_non_empty("store_id", &store_id).map_err(map_err)?;
    validate_non_empty("kind", &kind).map_err(map_err)?;

    ctx.db.diagnostic_log().insert(DiagnosticLog {
        id: 0,
        store_id,
        kind,
        payload_json,
        created_at_ms: timestamp_to_ms(ctx.timestamp),
    });
    Ok(())
}

// ---------------------------------------------------------------------------
// Phase-2 tables (explicit ThreadLifecycleState)
// ---------------------------------------------------------------------------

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

// ---------------------------------------------------------------------------
// Phase-2A Consolidated SQLite Domain Reducers
// ---------------------------------------------------------------------------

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_time_math() {
        let base = Timestamp::from_micros_since_unix_epoch(1_700_000_000_000_000);
        let sched = next_schedule_at(base, 60).expect("valid schedule");
        assert_eq!(
            sched,
            ScheduleAt::Time(Timestamp::from_micros_since_unix_epoch(
                1_700_000_060_000_000
            ))
        );
        assert!(next_schedule_at(base, 0).is_err());
        assert!(next_schedule_at(base, u64::MAX).is_err());
    }

    #[test]
    fn timestamp_to_ms_truncates_sub_millis() {
        let ts = Timestamp::from_micros_since_unix_epoch(1_700_000_000_123_999);
        assert_eq!(timestamp_to_ms(ts), 1_700_000_000_123);
    }
}
