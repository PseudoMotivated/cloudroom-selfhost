use cloudroom_selfhost_protocol::credentials::Access;
use cloudroom_selfhost_protocol::{
    DesiredSandboxState, RelayAction, RelayDeliveryState, SandboxLifecycle, SandboxPort,
    is_valid_thread_id, validate_json_value,
};
use spacetimedb::{ReducerContext, Table};

use super::{map_err, timestamp_to_ms, validate_non_empty};
use crate::tables::{
    DiagnosticLog, HistoryChunk, RelayMessage, Sandbox, config_entry, diagnostic_log,
    history_chunk, relay_message, sandbox,
};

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
    if !is_valid_thread_id(&thread_id) {
        return Err(format!("invalid thread_id: {thread_id:?}"));
    }
    if let Some(parent) = &parent_thread_id
        && !is_valid_thread_id(parent)
    {
        return Err(format!("invalid parent_thread_id: {parent:?}"));
    }
    validate_non_empty("sandbox_name", &sandbox_name).map_err(map_err)?;
    validate_non_empty("store_id", &store_id).map_err(map_err)?;
    validate_non_empty("core_url", &core_url).map_err(map_err)?;
    validate_non_empty("core_token", &core_token).map_err(map_err)?;
    Access::validate_stored(environment_id.as_deref(), secrets_json.as_deref(), allow_mac)?;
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
    if !is_valid_thread_id(&thread_id) {
        return Err(format!("invalid thread_id: {thread_id:?}"));
    }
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
    if !is_valid_thread_id(&thread_id) {
        return Err(format!("invalid thread_id: {thread_id:?}"));
    }
    if let Some(existing) = ctx.db.sandbox().thread_id().find(&thread_id) {
        ctx.db
            .config_entry()
            .key()
            .delete(format!("credentials.v1.{}", existing.sandbox_name));
    }
    ctx.db.sandbox().thread_id().delete(&thread_id);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[spacetimedb::reducer]
pub fn put_history_chunk(
    ctx: &ReducerContext,
    chunk_key: String,
    store_id: String,
    session_id: String,
    first_seq: u64,
    last_seq: u64,
    gzip_bytes: Vec<u8>,
    if_none_match_star: bool,
) -> Result<(), String> {
    validate_non_empty("chunk_key", &chunk_key).map_err(map_err)?;
    validate_non_empty("store_id", &store_id).map_err(map_err)?;
    validate_non_empty("session_id", &session_id).map_err(map_err)?;
    if last_seq < first_seq {
        return Err(format!("invalid chunk sequence range: {first_seq}..={last_seq}"));
    }
    let now_ms = timestamp_to_ms(ctx.timestamp);
    if let Some(existing) = ctx.db.history_chunk().chunk_key().find(&chunk_key) {
        if if_none_match_star {
            return Err("chunk_exists".into());
        }
        ctx.db.history_chunk().chunk_key().update(HistoryChunk {
            gzip_bytes,
            created_at_ms: now_ms,
            ..existing
        });
    } else {
        ctx.db.history_chunk().insert(HistoryChunk {
            chunk_key,
            store_id,
            session_id,
            first_seq,
            last_seq,
            gzip_bytes,
            created_at_ms: now_ms,
        });
    }
    Ok(())
}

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
    validate_json_value("payload_json", &payload_json).map_err(map_err)?;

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
        .find(id)
        .ok_or_else(|| "relay_not_found".to_string())?;
    let next = existing.delivery.transition(delivery).map_err(map_err)?;
    ctx.db.relay_message().id().update(RelayMessage {
        delivery: next,
        ..existing
    });
    Ok(())
}

#[spacetimedb::reducer]
pub fn append_diagnostic(
    ctx: &ReducerContext,
    store_id: String,
    kind: String,
    payload_json: String,
) -> Result<(), String> {
    validate_non_empty("store_id", &store_id).map_err(map_err)?;
    validate_non_empty("kind", &kind).map_err(map_err)?;
    validate_json_value("payload_json", &payload_json).map_err(map_err)?;

    ctx.db.diagnostic_log().insert(DiagnosticLog {
        id: 0,
        store_id,
        kind,
        payload_json,
        created_at_ms: timestamp_to_ms(ctx.timestamp),
    });
    Ok(())
}
