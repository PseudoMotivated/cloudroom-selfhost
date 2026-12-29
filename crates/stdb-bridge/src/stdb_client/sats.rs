use super::{
    CloudCommandKind, CloudCommandRecord, CloudCommandState, DesiredSandboxState,
    EnvironmentLifecycle, EnvironmentRowRecord, HistoryChunk, InteractionState, LoopMode,
    LoopOutboxItem, LoopRecord, LoopRunState, MachineLifecycle, PendingInteractionRecord,
    ProjectRecord, QueuedMessageRecord, QueuedMessageState, SandboxLifecycle, SandboxMachineRecord,
    SandboxPort, SandboxRecord, StoreError, ThreadEventRecord, ThreadLifecycleState,
    ThreadRowRecord, parse_sats_opt,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub fn unix_ms_to_iso8601(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub fn parse_sats_bytes(value: &Value) -> Result<Vec<u8>, StoreError> {
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let b = item
                    .as_u64()
                    .and_then(|n| u8::try_from(n).ok())
                    .ok_or_else(|| StoreError::Decode(format!("invalid byte element: {item}")))?;
                out.push(b);
            }
            Ok(out)
        }
        Value::String(s) => {
            if let Some(hex_str) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                hex::decode(hex_str)
                    .map_err(|e| StoreError::Decode(format!("invalid hex bytes: {e}")))
            } else if s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                hex::decode(s).map_err(|e| StoreError::Decode(format!("invalid hex bytes: {e}")))
            } else {
                BASE64_STANDARD
                    .decode(s)
                    .map_err(|e| StoreError::Decode(format!("invalid base64 bytes: {e}")))
            }
        }
        other => Err(StoreError::Decode(format!(
            "unexpected byte array encoding: {other}"
        ))),
    }
}

pub(super) fn parse_sql_rows(body: &Value) -> Result<Vec<HashMap<String, Value>>, StoreError> {
    let results = body
        .as_array()
        .ok_or_else(|| StoreError::Decode("expected array of SQL statement results".to_owned()))?;
    let Some(first) = results.first() else {
        return Ok(Vec::new());
    };
    let elements = first
        .pointer("/schema/elements")
        .and_then(Value::as_array)
        .ok_or_else(|| StoreError::Decode("missing schema.elements in SQL result".to_owned()))?;
    let col_specs: Vec<(String, Value)> = elements
        .iter()
        .enumerate()
        .map(|(idx, el)| {
            let raw = el.get("name").unwrap_or(&Value::Null);
            let name = parse_sats_opt(raw)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("col_{idx}"));
            let ty = el.get("algebraic_type").cloned().unwrap_or(Value::Null);
            (name, ty)
        })
        .collect();
    let rows = first
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| StoreError::Decode("missing rows array in SQL result".to_owned()))?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let cells = row
            .as_array()
            .ok_or_else(|| StoreError::Decode("expected SQL row to be an array".to_owned()))?;
        let mut map = HashMap::with_capacity(col_specs.len());
        for (idx, (name, ty)) in col_specs.iter().enumerate() {
            let raw = cells.get(idx).cloned().unwrap_or(Value::Null);
            let val = normalize_sats_sql_value(raw, ty);
            map.insert(name.clone(), val);
        }
        out.push(map);
    }
    Ok(out)
}

fn normalize_sats_sql_value(val: Value, ty: &Value) -> Value {
    let Some(ty_obj) = ty.as_object() else {
        return val;
    };
    if let Some(sum) = ty_obj.get("Sum").and_then(Value::as_object)
        && let Some(variants) = sum.get("variants").and_then(Value::as_array)
        && let Some(pair) = val.as_array()
        && pair.len() == 2
        && let Some(tag) = pair[0].as_u64().and_then(|n| usize::try_from(n).ok())
        && let Some(variant) = variants.get(tag)
        && let Some(vname) = variant
            .get("name")
            .and_then(parse_sats_opt)
            .and_then(Value::as_str)
    {
        let vty = variant.get("algebraic_type").unwrap_or(&Value::Null);
        let payload = normalize_sats_sql_value(pair[1].clone(), vty);
        let mut obj = Map::new();
        obj.insert(vname.to_owned(), payload);
        return Value::Object(obj);
    }
    if let Some(prod) = ty_obj.get("Product").and_then(Value::as_object)
        && let Some(elems) = prod.get("elements").and_then(Value::as_array)
        && !elems.is_empty()
        && let Some(items) = val.as_array()
    {
        let all_named = elems.iter().all(|e| {
            e.get("name")
                .and_then(parse_sats_opt)
                .and_then(Value::as_str)
                .is_some()
        });
        if all_named {
            let mut obj = Map::new();
            for (idx, elem) in elems.iter().enumerate() {
                if let Some(fname) = elem
                    .get("name")
                    .and_then(parse_sats_opt)
                    .and_then(Value::as_str)
                {
                    let ety = elem.get("algebraic_type").unwrap_or(&Value::Null);
                    let raw_item = items.get(idx).cloned().unwrap_or(Value::Null);
                    obj.insert(fname.to_owned(), normalize_sats_sql_value(raw_item, ety));
                }
            }
            return Value::Object(obj);
        }
    }
    if let Some(elem_ty) = ty_obj.get("Array")
        && let Some(items) = val.as_array()
    {
        return Value::Array(
            items
                .iter()
                .cloned()
                .map(|item| normalize_sats_sql_value(item, elem_ty))
                .collect(),
        );
    }
    val
}

pub(super) fn row_str(row: &HashMap<String, Value>, key: &str) -> Option<String> {
    row.get(key)
        .and_then(parse_sats_opt)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

pub(super) fn row_u64(row: &HashMap<String, Value>, key: &str) -> Option<u64> {
    row.get(key).and_then(parse_sats_opt).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn row_i64(row: &HashMap<String, Value>, key: &str) -> Option<i64> {
    row.get(key).and_then(parse_sats_opt).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

fn row_bool(row: &HashMap<String, Value>, key: &str) -> Option<bool> {
    row.get(key)
        .and_then(parse_sats_opt)
        .and_then(Value::as_bool)
}

pub(super) fn row_to_env_secret(row: &HashMap<String, Value>) -> Option<(String, String)> {
    let key = row_str(row, "key")?;
    let value = row_str(row, "value")?;
    Some((key, value))
}

pub(super) fn row_to_login(row: &HashMap<String, Value>) -> Option<(String, Value)> {
    let name = row_str(row, "name")?;
    let raw = row_str(row, "payload_json")?;
    let value = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
    Some((name, value))
}

fn parse_secrets_json(raw: Option<String>) -> Option<Vec<String>> {
    let raw = raw?;
    if raw.trim().is_empty() || raw.trim() == "null" {
        return None;
    }
    serde_json::from_str::<Option<Vec<String>>>(&raw)
        .ok()
        .flatten()
}

pub(super) fn row_to_sandbox(row: &HashMap<String, Value>) -> Result<SandboxRecord, StoreError> {
    let thread_id = row_str(row, "thread_id")
        .ok_or_else(|| StoreError::Decode("sandbox row missing thread_id".to_owned()))?;
    let sandbox_name = row_str(row, "sandbox_name")
        .ok_or_else(|| StoreError::Decode("sandbox row missing sandbox_name".to_owned()))?;
    let store_id = row_str(row, "store_id")
        .ok_or_else(|| StoreError::Decode("sandbox row missing store_id".to_owned()))?;
    let raw_port = row_u64(row, "core_port")
        .and_then(|p| u16::try_from(p).ok())
        .ok_or_else(|| StoreError::Decode("sandbox row missing valid core_port".to_owned()))?;
    let core_port = SandboxPort::new(raw_port)?;
    let core_url =
        row_str(row, "core_url").unwrap_or_else(|| format!("http://127.0.0.1:{}", core_port.get()));
    let core_token = row_str(row, "core_token")
        .ok_or_else(|| StoreError::Decode("sandbox row missing core_token".to_owned()))?;
    let parent_thread_id = row_str(row, "parent_thread_id").filter(|s| !s.is_empty());
    let environment_id = row_str(row, "environment_id").filter(|s| !s.is_empty());
    let secrets = parse_secrets_json(row_str(row, "secrets_json"));
    let allow_mac = row_bool(row, "allow_mac").unwrap_or(true);
    let gpu_attached = row_bool(row, "gpu_attached").unwrap_or(false);
    let desired_state = row
        .get("desired_state")
        .map(DesiredSandboxState::from_sats_json)
        .transpose()?
        .unwrap_or(DesiredSandboxState::Stopped);
    let lifecycle = row
        .get("lifecycle")
        .map(SandboxLifecycle::from_sats_json)
        .transpose()?
        .ok_or_else(|| StoreError::Decode("sandbox row missing lifecycle".to_owned()))?;
    let generation = row_u64(row, "generation").unwrap_or(1);
    let created_at_ms = row_i64(row, "created_at_ms")
        .or_else(|| row_i64(row, "created_at"))
        .unwrap_or_else(now_ms);
    let updated_at_ms = row_i64(row, "updated_at_ms")
        .or_else(|| row_i64(row, "updated_at"))
        .unwrap_or(created_at_ms);

    Ok(SandboxRecord {
        thread_id,
        sandbox_name,
        store_id,
        core_port,
        core_url,
        core_token,
        parent_thread_id,
        environment_id,
        secrets,
        allow_mac,
        gpu_attached,
        desired_state,
        lifecycle,
        generation,
        created_at_ms,
        updated_at_ms,
    })
}

pub(super) fn row_to_loop(row: &HashMap<String, Value>) -> Result<LoopRecord, StoreError> {
    let id = row_str(row, "loop_id")
        .or_else(|| row_str(row, "id"))
        .ok_or_else(|| StoreError::Decode("automation_loop row missing loop_id".to_owned()))?;
    let project_id = row_str(row, "project_id").unwrap_or_else(|| "personal".to_owned());
    let name = row_str(row, "name").unwrap_or_else(|| id.clone());
    let schedule_json = row_str(row, "schedule_json").unwrap_or_else(|| "{}".to_owned());
    let payload_json = row_str(row, "payload_json").unwrap_or_else(|| "{}".to_owned());
    let schedule = serde_json::from_str::<Value>(&schedule_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let payload = serde_json::from_str::<Value>(&payload_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mode = row
        .get("mode")
        .map(LoopMode::from_sats_json)
        .transpose()?
        .unwrap_or(LoopMode::ManualOnly);
    let created_at_ms = row_i64(row, "created_at_ms")
        .or_else(|| row_i64(row, "created_at"))
        .unwrap_or_else(now_ms);
    let updated_at_ms = row_i64(row, "updated_at_ms")
        .or_else(|| row_i64(row, "updated_at"))
        .unwrap_or(created_at_ms);
    let last_run_at_ms = row_i64(row, "last_run_at_ms").or_else(|| row_i64(row, "last_run_at"));

    Ok(LoopRecord {
        id,
        project_id,
        name,
        schedule,
        payload,
        mode,
        created_at_ms,
        updated_at_ms,
        last_run_at_ms,
    })
}

pub(super) fn row_to_chunk(row: &HashMap<String, Value>) -> Result<HistoryChunk, StoreError> {
    let chunk_key = row_str(row, "chunk_key")
        .ok_or_else(|| StoreError::Decode("history_chunk row missing chunk_key".to_owned()))?;
    let store_id = row_str(row, "store_id")
        .ok_or_else(|| StoreError::Decode("history_chunk row missing store_id".to_owned()))?;
    let session_id = row_str(row, "session_id")
        .ok_or_else(|| StoreError::Decode("history_chunk row missing session_id".to_owned()))?;
    let first_seq = row_u64(row, "first_seq").unwrap_or(0);
    let last_seq = row_u64(row, "last_seq").unwrap_or(first_seq);
    let bytes_val = row
        .get("gzip_bytes")
        .ok_or_else(|| StoreError::Decode("history_chunk row missing gzip_bytes".to_owned()))?;
    let gzip_bytes = parse_sats_bytes(bytes_val)?;
    Ok(HistoryChunk {
        chunk_key,
        store_id,
        session_id,
        first_seq,
        last_seq,
        gzip_bytes,
    })
}

pub(super) fn row_to_outbox(row: &HashMap<String, Value>) -> Result<LoopOutboxItem, StoreError> {
    let id = row_u64(row, "id")
        .ok_or_else(|| StoreError::Decode("loop_run_outbox row missing id".to_owned()))?;
    let loop_id = row_str(row, "loop_id")
        .ok_or_else(|| StoreError::Decode("loop_run_outbox row missing loop_id".to_owned()))?;
    let fired_at_ms = row_i64(row, "fired_at_ms").unwrap_or(0);
    let payload_json = row_str(row, "payload_json").unwrap_or_else(|| "{}".to_owned());
    let state = row
        .get("state")
        .map(LoopRunState::from_sats_json)
        .transpose()?
        .ok_or_else(|| StoreError::Decode("loop_run_outbox row missing state".to_owned()))?;
    Ok(LoopOutboxItem {
        id,
        loop_id,
        fired_at_ms,
        payload_json,
        state,
    })
}

pub(super) fn parse_optional_rows<T>(
    rows: &[HashMap<String, Value>],
    parse: impl Fn(&HashMap<String, Value>) -> Result<Option<T>, StoreError>,
) -> Result<Vec<T>, StoreError> {
    rows.iter()
        .filter_map(|row| parse(row).transpose())
        .collect()
}

pub(super) fn row_to_project(row: &HashMap<String, Value>) -> Option<ProjectRecord> {
    let id = row_str(row, "id")?;
    Some(ProjectRecord {
        id,
        name: row_str(row, "name").unwrap_or_default(),
        repo_url: row_str(row, "repo_url"),
        default_branch: row_str(row, "default_branch"),
        created_at_ms: row_i64(row, "created_at_ms").unwrap_or(0),
        updated_at_ms: row_i64(row, "updated_at_ms").unwrap_or(0),
    })
}

pub(super) fn row_to_thread(
    row: &HashMap<String, Value>,
) -> Result<Option<ThreadRowRecord>, StoreError> {
    let Some(id) = row_str(row, "id") else {
        return Ok(None);
    };
    let status = row
        .get("status")
        .map(ThreadLifecycleState::from_sats_json)
        .transpose()?
        .unwrap_or(ThreadLifecycleState::Idle);
    Ok(Some(ThreadRowRecord {
        id,
        project_id: row_str(row, "project_id").unwrap_or_default(),
        title: row_str(row, "title"),
        status,
        parent_thread_id: row_str(row, "parent_thread_id"),
        sandbox_thread_id: row_str(row, "sandbox_thread_id"),
        created_at_ms: row_i64(row, "created_at_ms").unwrap_or(0),
        updated_at_ms: row_i64(row, "updated_at_ms").unwrap_or(0),
    }))
}

pub(super) fn row_to_thread_event(
    row: &HashMap<String, Value>,
    thread_id: &str,
) -> Option<ThreadEventRecord> {
    let id = row_u64(row, "id")?;
    Some(ThreadEventRecord {
        id,
        thread_id: row_str(row, "thread_id").unwrap_or_else(|| thread_id.to_owned()),
        sequence: row_u64(row, "sequence").unwrap_or(0),
        kind: row_str(row, "kind").unwrap_or_default(),
        payload_json: row_str(row, "payload_json").unwrap_or_else(|| "{}".to_owned()),
        created_at_ms: row_i64(row, "created_at_ms").unwrap_or(0),
    })
}

pub(super) fn row_to_environment(
    row: &HashMap<String, Value>,
) -> Result<Option<EnvironmentRowRecord>, StoreError> {
    let Some(id) = row_str(row, "id") else {
        return Ok(None);
    };
    let lifecycle = row
        .get("lifecycle")
        .map(EnvironmentLifecycle::from_sats_json)
        .transpose()?
        .unwrap_or(EnvironmentLifecycle::Provisioning);
    Ok(Some(EnvironmentRowRecord {
        id,
        project_id: row_str(row, "project_id").unwrap_or_default(),
        host_id: row_str(row, "host_id").unwrap_or_default(),
        name: row_str(row, "name"),
        branch_name: row_str(row, "branch_name"),
        is_worktree: row_bool(row, "is_worktree").unwrap_or(false),
        owner_thread_id: row_str(row, "owner_thread_id"),
        lifecycle,
        created_at_ms: row_i64(row, "created_at_ms").unwrap_or(0),
        updated_at_ms: row_i64(row, "updated_at_ms").unwrap_or(0),
    }))
}

pub(super) fn row_to_queued_message(
    row: &HashMap<String, Value>,
) -> Result<Option<QueuedMessageRecord>, StoreError> {
    let Some(id) = row_str(row, "id") else {
        return Ok(None);
    };
    let state = row
        .get("state")
        .map(QueuedMessageState::from_sats_json)
        .transpose()?
        .unwrap_or(QueuedMessageState::Waiting(None));
    Ok(Some(QueuedMessageRecord {
        id,
        thread_id: row_str(row, "thread_id").unwrap_or_default(),
        content: row_str(row, "content").unwrap_or_default(),
        sender_thread_id: row_str(row, "sender_thread_id"),
        model: row_str(row, "model").unwrap_or_default(),
        sort_key: row_str(row, "sort_key").unwrap_or_default(),
        send_at_ms: row_i64(row, "send_at_ms"),
        state,
        created_at_ms: row_i64(row, "created_at_ms").unwrap_or(0),
        updated_at_ms: row_i64(row, "updated_at_ms").unwrap_or(0),
    }))
}

pub(super) fn row_to_interaction(
    row: &HashMap<String, Value>,
) -> Result<Option<PendingInteractionRecord>, StoreError> {
    let Some(id) = row_str(row, "id") else {
        return Ok(None);
    };
    let state = row
        .get("state")
        .map(InteractionState::from_sats_json)
        .transpose()?
        .unwrap_or(InteractionState::Pending);
    Ok(Some(PendingInteractionRecord {
        id,
        thread_id: row_str(row, "thread_id").unwrap_or_default(),
        origin_kind: row_str(row, "origin_kind").unwrap_or_else(|| "provider".to_owned()),
        provider_id: row_str(row, "provider_id"),
        plugin_id: row_str(row, "plugin_id"),
        payload_json: row_str(row, "payload_json").unwrap_or_else(|| "{}".to_owned()),
        state,
        expires_at_ms: row_i64(row, "expires_at_ms"),
        created_at_ms: row_i64(row, "created_at_ms").unwrap_or(0),
        updated_at_ms: row_i64(row, "updated_at_ms").unwrap_or(0),
    }))
}

pub(super) fn row_to_cloud_command(
    row: &HashMap<String, Value>,
) -> Result<Option<CloudCommandRecord>, StoreError> {
    let Some(id) = row_str(row, "id") else {
        return Ok(None);
    };
    let kind = row
        .get("kind")
        .map(CloudCommandKind::from_sats_json)
        .transpose()?
        .unwrap_or(CloudCommandKind::Prompt);
    let state = row
        .get("state")
        .map(CloudCommandState::from_sats_json)
        .transpose()?
        .unwrap_or(CloudCommandState::Sending);
    Ok(Some(CloudCommandRecord {
        id,
        thread_id: row_str(row, "thread_id").unwrap_or_default(),
        kind,
        input_json: row_str(row, "input_json").unwrap_or_else(|| "{}".to_owned()),
        state,
        created_at_ms: row_i64(row, "created_at_ms").unwrap_or(0),
        updated_at_ms: row_i64(row, "updated_at_ms").unwrap_or(0),
    }))
}

pub(super) fn row_to_sandbox_machine(
    row: &HashMap<String, Value>,
) -> Result<SandboxMachineRecord, StoreError> {
    let launch_key = row_str(row, "launch_key")
        .ok_or_else(|| StoreError::Decode("sandbox_machine missing launch_key".to_owned()))?;
    let sandbox_name = row_str(row, "sandbox_name")
        .ok_or_else(|| StoreError::Decode("sandbox_machine missing sandbox_name".to_owned()))?;
    let template_name = row_str(row, "template_name")
        .ok_or_else(|| StoreError::Decode("sandbox_machine missing template_name".to_owned()))?;
    let lifecycle = row
        .get("lifecycle")
        .map(MachineLifecycle::from_sats_json)
        .transpose()?
        .ok_or_else(|| StoreError::Decode("sandbox_machine missing lifecycle".to_owned()))?;
    let created_at_ms = row_i64(row, "created_at_ms").unwrap_or(0);
    let updated_at_ms = row_i64(row, "updated_at_ms").unwrap_or(created_at_ms);
    Ok(SandboxMachineRecord {
        launch_key,
        sandbox_name,
        host_id: row_str(row, "host_id"),
        gate_token_hash: row_str(row, "gate_token_hash"),
        template_name,
        lifecycle,
        created_at_ms,
        updated_at_ms,
    })
}
