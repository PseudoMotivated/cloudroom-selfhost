use super::logins::inject_saved_logins;
use super::non_empty_str;
use super::wake::wake_lock_for;
use crate::AppState;
use crate::config::random_hex_32;
use crate::stdb_client::{MachineLifecycle, SandboxMachineRecord, now_ms};
use cloudroom_lxc_driver::{CreateMachineOptions, ExecOptions, SandboxState};
use http::StatusCode;
use ring::digest::{SHA256, digest};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(digest(&SHA256, bytes).as_ref())
}

pub fn machine_sandbox_name(launch_key: &str) -> String {
    let hash = sha256_hex(launch_key.as_bytes());
    format!("room-mach-{}", &hash[..16])
}

fn unwrap_launch_key(raw: &str) -> String {
    if raw.starts_with('[')
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw)
        && items.len() == 2
        && items[0].is_string()
        && let Some(inner) = items[1].as_str().map(str::trim).filter(|s| !s.is_empty())
    {
        return inner.to_owned();
    }
    raw.to_owned()
}

async fn resolve_machine_record(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<Option<SandboxMachineRecord>, String> {
    if let Some(raw_key) = non_empty_str(body.get("key")) {
        let key = unwrap_launch_key(&raw_key);
        if let Some(rec) = state
            .store
            .get_sandbox_machine(&key)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(Some(rec));
        }
    }
    if let Some(host_id) = non_empty_str(body.get("hostId"))
        && let Some(rec) = state
            .store
            .get_sandbox_machine_by_host(&host_id)
            .await
            .map_err(|e| e.to_string())?
    {
        return Ok(Some(rec));
    }
    if let Some(sandbox_name) = non_empty_str(body.get("sandboxName"))
        && let Some(rec) = state
            .store
            .get_sandbox_machine_by_name(&sandbox_name)
            .await
            .map_err(|e| e.to_string())?
    {
        return Ok(Some(rec));
    }
    Ok(None)
}

fn machine_summary_json(rec: &SandboxMachineRecord) -> Value {
    json!({
        "launchKey": rec.launch_key,
        "sandboxName": rec.sandbox_name,
        "hostId": rec.host_id,
        "hasGrant": rec.gate_token_hash.is_some(),
        "template": rec.template_name,
        "lifecycle": rec.lifecycle.as_str(),
        "createdAt": rec.created_at_ms,
        "updatedAt": rec.updated_at_ms,
    })
}

async fn handle_allocate(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let Some(raw_key) = non_empty_str(body.get("key")) else {
        return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing machine key." })));
    };
    let key = unwrap_launch_key(&raw_key);
    let gate_port = state.config.machine_gate_port;
    if gate_port == 0 {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "Sandbox machine gate is disabled (CLOUDROOM_MACHINE_GATE_PORT=0)." }),
        ));
    }

    let lock = wake_lock_for(state, &format!("machine:{key}")).await;
    let _guard = lock.lock().await;

    if let Some(existing) = state
        .store
        .get_sandbox_machine(&key)
        .await
        .map_err(|e| e.to_string())?
    {
        let status = if existing.lifecycle == MachineLifecycle::Removed {
            SandboxState::Missing
        } else {
            state
                .driver
                .status(&existing.sandbox_name)
                .await
                .map_err(|e| e.to_string())?
        };
        if status == SandboxState::Missing {
            state
                .store
                .delete_sandbox_machine(&key)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            if status == SandboxState::Stopped {
                state
                    .driver
                    .start(&existing.sandbox_name)
                    .await
                    .map_err(|e| e.to_string())?;
                inject_saved_logins(state, &existing.sandbox_name).await;
            }
            if existing.lifecycle != MachineLifecycle::Running {
                state
                    .store
                    .update_sandbox_machine_state(&key, MachineLifecycle::Running)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            return Ok((
                StatusCode::OK,
                json!({
                    "launchKey": existing.launch_key,
                    "sandboxName": existing.sandbox_name,
                    "template": existing.template_name,
                    "gatePort": gate_port,
                    "lifecycle": MachineLifecycle::Running.as_str(),
                }),
            ));
        }
    }

    let template_path = state.config.template_state_path.clone();
    let _template_lock = tokio::task::spawn_blocking(move || {
        crate::state_cli::lock_template_directory(&template_path, false)
    })
    .await
    .map_err(|e| e.to_string())??;
    let active_template = match non_empty_str(body.get("template")) {
        Some(explicit) => explicit,
        None => state
            .config
            .resolve_active_sandbox_template()?
            .ok_or_else(|| {
                "No active sandbox template is configured; run cloudroom-self-update --template."
                    .to_owned()
            })?,
    };

    let sandbox_name = machine_sandbox_name(&key);
    let now = now_ms();
    let allocating = SandboxMachineRecord {
        launch_key: key.clone(),
        sandbox_name: sandbox_name.clone(),
        host_id: None,
        gate_token_hash: None,
        template_name: active_template.clone(),
        lifecycle: MachineLifecycle::Allocating,
        created_at_ms: now,
        updated_at_ms: now,
    };
    state
        .store
        .upsert_sandbox_machine(allocating)
        .await
        .map_err(|e| e.to_string())?;

    let mut labels = BTreeMap::new();
    labels.insert("machine.key".to_owned(), key.clone());
    crate::reaper::enforce_max_running_machines(state, &key).await;
    let create_res = state
        .driver
        .create_machine(
            &sandbox_name,
            CreateMachineOptions {
                template: active_template.clone(),
                machine_gate_port: gate_port,
                profiles: state.config.sandbox_profiles.clone(),
                memory_limit: Some(state.config.sandbox_memory_limit.clone()),
                cpu_limit: Some(state.config.sandbox_cpu_limit.clone()),
                pids_limit: Some(state.config.sandbox_pids_limit.clone()),
                attach_gpu: state.config.attach_gpu_by_default,
                storage_pool: state.config.storage_pool.clone(),
                labels,
            },
        )
        .await;
    if let Err(err) = create_res {
        let _ = state.store.delete_sandbox_machine(&key).await;
        return Err(err.to_string());
    }

    inject_saved_logins(state, &sandbox_name).await;
    state
        .store
        .update_sandbox_machine_state(&key, MachineLifecycle::Running)
        .await
        .map_err(|e| e.to_string())?;
    state.touch_machine_activity(&key).await;

    Ok((
        StatusCode::OK,
        json!({
            "launchKey": key,
            "sandboxName": sandbox_name,
            "template": active_template,
            "gatePort": gate_port,
            "lifecycle": MachineLifecycle::Running.as_str(),
        }),
    ))
}

async fn handle_exec(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let Some(rec) = resolve_machine_record(state, body).await? else {
        return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox machine not found." })));
    };
    let Some(raw_cmd) = body.get("command").and_then(Value::as_array) else {
        return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing command array." })));
    };
    let mut command = Vec::with_capacity(raw_cmd.len());
    for arg in raw_cmd {
        let Some(text) = arg.as_str() else {
            return Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": "Every command argument must be a string." }),
            ));
        };
        command.push(text.to_owned());
    }
    if command.is_empty() {
        return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Command array must not be empty." })));
    }

    let (uid, gid) = state
        .driver
        .resolve_user_ids(&rec.sandbox_name, "cloudroom-agent")
        .await
        .map_err(|e| e.to_string())?;
    let mut env = BTreeMap::new();
    env.insert("HOME".to_owned(), "/home/cloudroom-agent".to_owned());
    env.insert(
        "PATH".to_owned(),
        "/home/cloudroom-agent/.local/bin:/usr/local/bin:/usr/bin:/bin".to_owned(),
    );
    let stdin = body
        .get("stdin")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec());
    let timeout_ms = body.get("timeoutMs").and_then(Value::as_u64);
    let cwd = non_empty_str(body.get("cwd"));

    let outcome = state
        .driver
        .exec(
            &rec.sandbox_name,
            command,
            ExecOptions {
                env,
                cwd,
                timeout_ms,
                user: Some(uid),
                group: Some(gid),
                stdin,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    state.touch_machine_activity(&rec.launch_key).await;
    if let Some(host_id) = rec.host_id.as_deref() {
        state.touch_machine_activity(host_id).await;
    }

    Ok((
        StatusCode::OK,
        json!({
            "exitCode": outcome.exit_code(),
            "timedOut": outcome.timed_out(),
            "stdout": outcome.stdout(),
            "stderr": outcome.stderr(),
        }),
    ))
}

async fn handle_mint_grant(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let Some(raw_key) = non_empty_str(body.get("key")) else {
        return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing machine key." })));
    };
    let key = unwrap_launch_key(&raw_key);
    let Some(host_id) = non_empty_str(body.get("hostId")) else {
        return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing hostId." })));
    };
    let gate_port = state.config.machine_gate_port;
    if gate_port == 0 {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "Sandbox machine gate is disabled (CLOUDROOM_MACHINE_GATE_PORT=0)." }),
        ));
    }
    let Some(rec) = state
        .store
        .get_sandbox_machine(&key)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox machine not found." })));
    };
    let token = random_hex_32().map_err(|e| e.to_string())?;
    let token_hash = sha256_hex(token.as_bytes());
    state
        .store
        .set_sandbox_machine_grant(&rec.launch_key, Some(host_id.clone()), Some(token_hash))
        .await
        .map_err(|e| e.to_string())?;
    state.touch_machine_activity(&rec.launch_key).await;
    state.touch_machine_activity(&host_id).await;
    Ok((
        StatusCode::OK,
        json!({
            "id": host_id,
            "serverUrl": format!("http://127.0.0.1:{gate_port}"),
            "headers": {
                "x-room-connect-machine": token,
            },
        }),
    ))
}

async fn handle_revoke_grant(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    if let Some(rec) = resolve_machine_record(state, body).await? {
        state
            .store
            .set_sandbox_machine_grant(&rec.launch_key, rec.host_id, None)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok((StatusCode::OK, json!({ "ok": true })))
}

async fn handle_suspend(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let Some(rec) = resolve_machine_record(state, body).await? else {
        return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox machine not found." })));
    };
    let lock = wake_lock_for(state, &format!("machine:{}", rec.launch_key)).await;
    let _guard = lock.lock().await;
    state
        .driver
        .stop(&rec.sandbox_name, false)
        .await
        .map_err(|e| e.to_string())?;
    state
        .store
        .update_sandbox_machine_state(&rec.launch_key, MachineLifecycle::Suspended)
        .await
        .map_err(|e| e.to_string())?;
    Ok((
        StatusCode::OK,
        json!({
            "ok": true,
            "sandboxName": rec.sandbox_name,
            "lifecycle": MachineLifecycle::Suspended.as_str(),
        }),
    ))
}

async fn handle_resume(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let Some(rec) = resolve_machine_record(state, body).await? else {
        return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox machine not found." })));
    };
    let lock = wake_lock_for(state, &format!("machine:{}", rec.launch_key)).await;
    let _guard = lock.lock().await;
    let status = state
        .driver
        .status(&rec.sandbox_name)
        .await
        .map_err(|e| e.to_string())?;
    if status == SandboxState::Missing {
        return Ok((
            StatusCode::GONE,
            json!({ "error": format!("Sandbox container {} no longer exists.", rec.sandbox_name) }),
        ));
    }
    if status == SandboxState::Stopped {
        crate::reaper::enforce_max_running_machines(state, &rec.launch_key).await;
        state
            .driver
            .start(&rec.sandbox_name)
            .await
            .map_err(|e| e.to_string())?;
    }
    inject_saved_logins(state, &rec.sandbox_name).await;
    state
        .store
        .update_sandbox_machine_state(&rec.launch_key, MachineLifecycle::Running)
        .await
        .map_err(|e| e.to_string())?;
    state.touch_machine_activity(&rec.launch_key).await;
    if let Some(host_id) = rec.host_id.as_deref() {
        state.touch_machine_activity(host_id).await;
    }
    Ok((
        StatusCode::OK,
        json!({
            "ok": true,
            "sandboxName": rec.sandbox_name,
            "lifecycle": MachineLifecycle::Running.as_str(),
        }),
    ))
}

async fn handle_remove(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    if let Some(rec) = resolve_machine_record(state, body).await? {
        let lock = wake_lock_for(state, &format!("machine:{}", rec.launch_key)).await;
        let _guard = lock.lock().await;
        let _ = state
            .store
            .set_sandbox_machine_grant(&rec.launch_key, rec.host_id.clone(), None)
            .await;
        state
            .driver
            .delete(&rec.sandbox_name)
            .await
            .map_err(|e| e.to_string())?;
        state
            .store
            .delete_sandbox_machine(&rec.launch_key)
            .await
            .map_err(|e| e.to_string())?;
        state
            .forget_machine_activity(&rec.launch_key, rec.host_id.as_deref())
            .await;
    } else if let Some(sandbox_name) = non_empty_str(body.get("sandboxName")) {
        state
            .driver
            .delete(&sandbox_name)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok((StatusCode::OK, json!({ "ok": true })))
}

async fn handle_reconcile_cleanup(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let Some(raw_key) = non_empty_str(body.get("key")) else {
        return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing machine key." })));
    };
    let key = unwrap_launch_key(&raw_key);
    let lock = wake_lock_for(state, &format!("machine:{key}")).await;
    let _guard = lock.lock().await;
    let deterministic = machine_sandbox_name(&key);
    if let Some(rec) = state
        .store
        .get_sandbox_machine(&key)
        .await
        .map_err(|e| e.to_string())?
    {
        let _ = state
            .store
            .set_sandbox_machine_grant(&rec.launch_key, rec.host_id.clone(), None)
            .await;
        state
            .driver
            .delete(&rec.sandbox_name)
            .await
            .map_err(|e| e.to_string())?;
        if rec.sandbox_name != deterministic {
            state
                .driver
                .delete(&deterministic)
                .await
                .map_err(|e| e.to_string())?;
        }
        state
            .store
            .delete_sandbox_machine(&rec.launch_key)
            .await
            .map_err(|e| e.to_string())?;
        state
            .forget_machine_activity(&rec.launch_key, rec.host_id.as_deref())
            .await;
    } else {
        state
            .driver
            .delete(&deterministic)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok((StatusCode::OK, json!({ "ok": true })))
}

pub(super) async fn handle_machines(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "allocate" => handle_allocate(state, body).await,
        "exec" => handle_exec(state, body).await,
        "mintGrant" | "mint_grant" => handle_mint_grant(state, body).await,
        "revokeGrant" | "revoke_grant" => handle_revoke_grant(state, body).await,
        "suspend" => handle_suspend(state, body).await,
        "resume" => handle_resume(state, body).await,
        "remove" => handle_remove(state, body).await,
        "reconcileCleanup" | "reconcile_cleanup" => handle_reconcile_cleanup(state, body).await,
        "list" => {
            let machines: Vec<Value> = state
                .store
                .list_sandbox_machines()
                .await
                .map_err(|e| e.to_string())?
                .iter()
                .map(machine_summary_json)
                .collect();
            Ok((StatusCode::OK, json!({ "machines": machines })))
        }
        _ => Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Unsupported machines action: {action}") }),
        )),
    }
}
