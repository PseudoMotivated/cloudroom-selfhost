use cloudroom_selfhost_protocol::{MachineLifecycle, is_valid_launch_key};
use spacetimedb::{ReducerContext, Table};

use super::{map_err, timestamp_to_ms, validate_non_empty};
use crate::tables::{SandboxMachine, config_entry, sandbox_machine};

#[spacetimedb::reducer]
pub fn upsert_sandbox_machine(
    ctx: &ReducerContext,
    launch_key: String,
    sandbox_name: String,
    host_id: Option<String>,
    gate_token_hash: Option<String>,
    template_name: String,
    lifecycle: MachineLifecycle,
) -> Result<(), String> {
    if !is_valid_launch_key(&launch_key) {
        return Err(format!("invalid launch_key: {launch_key:?}"));
    }
    validate_non_empty("sandbox_name", &sandbox_name).map_err(map_err)?;
    validate_non_empty("template_name", &template_name).map_err(map_err)?;
    if let Some(host_id) = &host_id {
        validate_non_empty("host_id", host_id).map_err(map_err)?;
    }
    if let Some(gate_token_hash) = &gate_token_hash {
        validate_non_empty("gate_token_hash", gate_token_hash).map_err(map_err)?;
    }

    let machines = ctx.db.sandbox_machine();
    if let Some(other) = machines.sandbox_name().find(&sandbox_name)
        && other.launch_key != launch_key
    {
        return Err(format!(
            "sandbox_name {sandbox_name:?} already belongs to another launch key"
        ));
    }

    let existing = machines.launch_key().find(&launch_key);
    let now_ms = timestamp_to_ms(ctx.timestamp);
    let mut row = SandboxMachine {
        launch_key,
        sandbox_name,
        host_id,
        gate_token_hash,
        template_name,
        lifecycle,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    if let Some(existing) = existing {
        row.lifecycle = existing.lifecycle.transition(lifecycle).map_err(map_err)?;
        row.created_at_ms = existing.created_at_ms;
        machines.launch_key().update(row);
    } else {
        machines.insert(row);
    }
    Ok(())
}

#[spacetimedb::reducer]
pub fn update_sandbox_machine_state(
    ctx: &ReducerContext,
    launch_key: String,
    lifecycle: MachineLifecycle,
) -> Result<(), String> {
    if !is_valid_launch_key(&launch_key) {
        return Err(format!("invalid launch_key: {launch_key:?}"));
    }
    let machines = ctx.db.sandbox_machine();
    let mut row = machines
        .launch_key()
        .find(&launch_key)
        .ok_or_else(|| "sandbox_machine_not_found".to_owned())?;
    row.lifecycle = row.lifecycle.transition(lifecycle).map_err(map_err)?;
    row.updated_at_ms = timestamp_to_ms(ctx.timestamp);
    machines.launch_key().update(row);
    Ok(())
}

#[spacetimedb::reducer]
pub fn set_sandbox_machine_grant(
    ctx: &ReducerContext,
    launch_key: String,
    host_id: Option<String>,
    gate_token_hash: Option<String>,
) -> Result<(), String> {
    if !is_valid_launch_key(&launch_key) {
        return Err(format!("invalid launch_key: {launch_key:?}"));
    }
    let machines = ctx.db.sandbox_machine();
    let mut row = machines
        .launch_key()
        .find(&launch_key)
        .ok_or_else(|| "sandbox_machine_not_found".to_owned())?;
    if let Some(host_id) = &host_id {
        validate_non_empty("host_id", host_id).map_err(map_err)?;
    }
    if let Some(gate_token_hash) = &gate_token_hash {
        validate_non_empty("gate_token_hash", gate_token_hash).map_err(map_err)?;
    }
    row.host_id = host_id;
    row.gate_token_hash = gate_token_hash;
    row.updated_at_ms = timestamp_to_ms(ctx.timestamp);
    machines.launch_key().update(row);
    Ok(())
}

#[spacetimedb::reducer]
pub fn delete_sandbox_machine(ctx: &ReducerContext, launch_key: String) -> Result<(), String> {
    if !is_valid_launch_key(&launch_key) {
        return Err(format!("invalid launch_key: {launch_key:?}"));
    }
    if let Some(existing) = ctx.db.sandbox_machine().launch_key().find(&launch_key) {
        ctx.db
            .config_entry()
            .key()
            .delete(format!("credentials.v1.{}", existing.sandbox_name));
    }
    ctx.db
        .config_entry()
        .key()
        .delete(format!("machine-policy.v1.{launch_key}"));
    ctx.db.sandbox_machine().launch_key().delete(&launch_key);
    Ok(())
}
