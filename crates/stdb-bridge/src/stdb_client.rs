use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use cloudroom_lxc_driver::BoxFuture;
pub use cloudroom_selfhost_protocol::{
    CloudCommandKind, CloudCommandState, DesiredSandboxState, EnvironmentLifecycle,
    InteractionState, LoopMode, LoopRunState, QueuedMessageState, RelayAction, RelayDeliveryState,
    SandboxLifecycle, SandboxPort, StateError, ThreadLifecycleState, parse_sats_opt, sats_opt,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Howard Hinnant civil-from-days conversion to ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SS.sssZ`).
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

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("chunk_exists: {0}")]
    ChunkExists(String),
    #[error("state transition error: {0}")]
    InvalidState(#[from] StateError),
    #[error("http error talking to SpacetimeDB: {0}")]
    Http(#[from] reqwest::Error),
    #[error("SpacetimeDB returned status {status}: {body}")]
    Remote { status: u16, body: String },
    #[error("SpacetimeDB response decode error: {0}")]
    Decode(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SandboxRecord {
    pub thread_id: String,
    pub sandbox_name: String,
    pub store_id: String,
    pub core_port: SandboxPort,
    pub core_url: String,
    pub core_token: String,
    pub parent_thread_id: Option<String>,
    pub environment_id: Option<String>,
    pub secrets: Option<Vec<String>>,
    pub allow_mac: bool,
    pub gpu_attached: bool,
    pub desired_state: DesiredSandboxState,
    pub lifecycle: SandboxLifecycle,
    pub generation: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl SandboxRecord {
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.lifecycle.session_id()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryChunk {
    pub chunk_key: String,
    pub store_id: String,
    pub session_id: String,
    pub first_seq: u64,
    pub last_seq: u64,
    pub gzip_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoopRecord {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub schedule: Map<String, Value>,
    pub payload: Map<String, Value>,
    pub mode: LoopMode,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub last_run_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoopOutboxItem {
    pub id: u64,
    pub loop_id: String,
    pub fired_at_ms: i64,
    pub payload_json: String,
    pub state: LoopRunState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelayMessageRecord {
    pub id: u64,
    pub from_thread_id: String,
    pub to_thread_id: String,
    pub request_id: String,
    pub action: RelayAction,
    pub payload_json: String,
    pub delivery: RelayDeliveryState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub repo_url: Option<String>,
    pub default_branch: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadRowRecord {
    pub id: String,
    pub project_id: String,
    pub title: Option<String>,
    pub status: ThreadLifecycleState,
    pub parent_thread_id: Option<String>,
    pub sandbox_thread_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadEventRecord {
    pub id: u64,
    pub thread_id: String,
    pub sequence: u64,
    pub kind: String,
    pub payload_json: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentRowRecord {
    pub id: String,
    pub project_id: String,
    pub host_id: String,
    pub name: Option<String>,
    pub branch_name: Option<String>,
    pub is_worktree: bool,
    pub owner_thread_id: Option<String>,
    pub lifecycle: EnvironmentLifecycle,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedMessageRecord {
    pub id: String,
    pub thread_id: String,
    pub content: String,
    pub sender_thread_id: Option<String>,
    pub model: String,
    pub sort_key: String,
    pub send_at_ms: Option<i64>,
    pub state: QueuedMessageState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingInteractionRecord {
    pub id: String,
    pub thread_id: String,
    pub origin_kind: String,
    pub provider_id: Option<String>,
    pub plugin_id: Option<String>,
    pub payload_json: String,
    pub state: InteractionState,
    pub expires_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudCommandRecord {
    pub id: String,
    pub thread_id: String,
    pub kind: CloudCommandKind,
    pub input_json: String,
    pub state: CloudCommandState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

pub trait StateStore: Send + Sync {
    fn get_config(&self, key: &str) -> BoxFuture<'_, Result<Option<String>, StoreError>>;
    fn set_config(&self, key: &str, value_json: &str) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_env_secrets(&self) -> BoxFuture<'_, Result<BTreeMap<String, String>, StoreError>>;
    fn set_env_secret(&self, key: &str, value: &str) -> BoxFuture<'_, Result<(), StoreError>>;
    fn delete_env_secret(&self, key: &str) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_logins(&self) -> BoxFuture<'_, Result<BTreeMap<String, Value>, StoreError>>;
    fn set_login(&self, name: &str, payload_json: &str) -> BoxFuture<'_, Result<(), StoreError>>;
    fn delete_login(&self, name: &str) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_sandboxes(&self) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>>;
    fn get_sandbox(&self, thread_id: &str) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>>;
    fn get_sandbox_by_store(
        &self,
        store_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>>;
    fn list_children(&self, parent_thread_id: &str) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>>;
    fn upsert_sandbox(&self, record: SandboxRecord) -> BoxFuture<'_, Result<SandboxRecord, StoreError>>;
    fn update_sandbox_state(
        &self,
        thread_id: &str,
        desired_state: DesiredSandboxState,
        lifecycle: SandboxLifecycle,
    ) -> BoxFuture<'_, Result<(), StoreError>>;
    fn delete_sandbox(&self, thread_id: &str) -> BoxFuture<'_, Result<bool, StoreError>>;

    fn put_history_chunk(
        &self,
        chunk: HistoryChunk,
        if_none_match_star: bool,
    ) -> BoxFuture<'_, Result<(), StoreError>>;
    fn list_history_chunks(
        &self,
        store_id: &str,
        session_id: &str,
    ) -> BoxFuture<'_, Result<Vec<HistoryChunk>, StoreError>>;

    fn enqueue_relay(
        &self,
        from_thread_id: &str,
        to_thread_id: &str,
        request_id: &str,
        action: RelayAction,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<Option<u64>, StoreError>>;
    fn ack_relay(
        &self,
        id: u64,
        delivery: RelayDeliveryState,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_loops(&self) -> BoxFuture<'_, Result<Vec<LoopRecord>, StoreError>>;
    fn get_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<Option<LoopRecord>, StoreError>>;
    fn upsert_loop(&self, record: LoopRecord) -> BoxFuture<'_, Result<LoopRecord, StoreError>>;
    fn delete_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<bool, StoreError>>;

    fn list_pending_loop_runs(&self) -> BoxFuture<'_, Result<Vec<LoopOutboxItem>, StoreError>>;
    fn ack_loop_run(
        &self,
        id: u64,
        next_state: LoopRunState,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn append_diagnostic(
        &self,
        store_id: &str,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StoreError>>;
    fn upsert_project(&self, record: ProjectRecord) -> BoxFuture<'_, Result<(), StoreError>>;
    fn list_threads(&self) -> BoxFuture<'_, Result<Vec<ThreadRowRecord>, StoreError>>;
    fn upsert_thread_row(&self, record: ThreadRowRecord) -> BoxFuture<'_, Result<(), StoreError>>;
    fn list_thread_events(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<ThreadEventRecord>, StoreError>>;
    fn append_thread_event(
        &self,
        thread_id: &str,
        sequence: u64,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_environments(&self) -> BoxFuture<'_, Result<Vec<EnvironmentRowRecord>, StoreError>>;
    fn upsert_environment(
        &self,
        record: EnvironmentRowRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_queued_messages(&self) -> BoxFuture<'_, Result<Vec<QueuedMessageRecord>, StoreError>>;
    fn upsert_queued_message(
        &self,
        record: QueuedMessageRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_interactions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<PendingInteractionRecord>, StoreError>>;
    fn upsert_interaction(
        &self,
        record: PendingInteractionRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_cloud_commands(&self) -> BoxFuture<'_, Result<Vec<CloudCommandRecord>, StoreError>>;
    fn upsert_cloud_command(
        &self,
        record: CloudCommandRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;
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
                hex::decode(s)
                    .map_err(|e| StoreError::Decode(format!("invalid hex bytes: {e}")))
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

/// Escape single quotes for SpacetimeDB SQL string literals.
pub fn sql_escape(input: &str) -> String {
    input.replace('\'', "''")
}

pub fn sql_quote(input: &str) -> String {
    format!("'{}'", sql_escape(input))
}

fn parse_sql_rows(body: &Value) -> Result<Vec<HashMap<String, Value>>, StoreError> {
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

/// Convert SpacetimeDB 2.x HTTP SQL positional `[tag, payload]` sums and positional products
/// into canonical named SATS-JSON objects using the `algebraic_type` returned alongside `rows`.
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
        let all_named = elems
            .iter()
            .all(|e| e.get("name").and_then(parse_sats_opt).and_then(Value::as_str).is_some());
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

fn row_str(row: &HashMap<String, Value>, key: &str) -> Option<String> {
    row.get(key)
        .and_then(parse_sats_opt)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn row_u64(row: &HashMap<String, Value>, key: &str) -> Option<u64> {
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
    row.get(key).and_then(parse_sats_opt).and_then(Value::as_bool)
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

fn row_to_sandbox(row: &HashMap<String, Value>) -> Result<SandboxRecord, StoreError> {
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
    let core_url = row_str(row, "core_url")
        .unwrap_or_else(|| format!("http://127.0.0.1:{}", core_port.get()));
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

fn row_to_loop(row: &HashMap<String, Value>) -> Result<LoopRecord, StoreError> {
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

fn row_to_chunk(row: &HashMap<String, Value>) -> Result<HistoryChunk, StoreError> {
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

fn row_to_outbox(row: &HashMap<String, Value>) -> Result<LoopOutboxItem, StoreError> {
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

/// Production `StateStore` backed by SpacetimeDB HTTP SQL + Reducer endpoints.
#[derive(Clone)]
pub struct SpacetimeStore {
    client: reqwest::Client,
    base_url: String,
    db: String,
    token: Option<String>,
}

impl SpacetimeStore {
    pub fn new(
        base_url: impl Into<String>,
        db: impl Into<String>,
        token: Option<String>,
        client: reqwest::Client,
    ) -> Self {
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            db: db.into(),
            token: token.filter(|t| !t.trim().is_empty()),
        }
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(token) => req.bearer_auth(token),
            None => req,
        }
    }

    pub async fn sql(&self, query: &str) -> Result<Vec<HashMap<String, Value>>, StoreError> {
        let url = format!("{}/v1/database/{}/sql", self.base_url, self.db);
        let resp = self
            .apply_auth(self.client.post(url))
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .body(query.to_owned())
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(StoreError::Remote {
                status: status.as_u16(),
                body: text,
            });
        }
        let value: Value = serde_json::from_str(&text)?;
        parse_sql_rows(&value)
    }

    pub async fn call_reducer(&self, name: &str, args: Value) -> Result<String, StoreError> {
        let url = format!("{}/v1/database/{}/call/{name}", self.base_url, self.db);
        let resp = self
            .apply_auth(self.client.post(url))
            .json(&args)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            if text.contains("chunk_exists") {
                return Err(StoreError::ChunkExists(text));
            }
            return Err(StoreError::Remote {
                status: status.as_u16(),
                body: text,
            });
        }
        Ok(text)
    }
}

impl StateStore for SpacetimeStore {
    fn get_config(&self, key: &str) -> BoxFuture<'_, Result<Option<String>, StoreError>> {
        let key = key.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT value_json FROM config_entry WHERE key = {}",
                sql_quote(&key)
            );
            let rows = self.sql(&query).await?;
            Ok(rows.first().and_then(|r| row_str(r, "value_json")))
        })
    }

    fn set_config(&self, key: &str, value_json: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let key = key.to_owned();
        let value_json = value_json.to_owned();
        Box::pin(async move {
            self.call_reducer("set_config", json!([key, value_json]))
                .await?;
            Ok(())
        })
    }

    fn list_env_secrets(&self) -> BoxFuture<'_, Result<BTreeMap<String, String>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT key, value FROM env_secret").await?;
            let mut out = BTreeMap::new();
            for row in rows {
                if let (Some(k), Some(v)) = (row_str(&row, "key"), row_str(&row, "value")) {
                    out.insert(k, v);
                }
            }
            Ok(out)
        })
    }

    fn set_env_secret(&self, key: &str, value: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let key = key.to_owned();
        let value = value.to_owned();
        Box::pin(async move {
            self.call_reducer("set_env_secret", json!([key, value]))
                .await?;
            Ok(())
        })
    }

    fn delete_env_secret(&self, key: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.call_reducer("delete_env_secret", json!([key])).await?;
            Ok(())
        })
    }

    fn list_logins(&self) -> BoxFuture<'_, Result<BTreeMap<String, Value>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT name, payload_json FROM login_entry").await?;
            let mut out = BTreeMap::new();
            for row in rows {
                if let (Some(name), Some(raw)) =
                    (row_str(&row, "name"), row_str(&row, "payload_json"))
                {
                    let val = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
                    out.insert(name, val);
                }
            }
            Ok(out)
        })
    }

    fn set_login(&self, name: &str, payload_json: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let name = name.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
            self.call_reducer("set_login", json!([name, payload_json]))
                .await?;
            Ok(())
        })
    }

    fn delete_login(&self, name: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let name = name.to_owned();
        Box::pin(async move {
            self.call_reducer("delete_login", json!([name])).await?;
            Ok(())
        })
    }

    fn list_sandboxes(&self) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM sandbox").await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                out.push(row_to_sandbox(row)?);
            }
            Ok(out)
        })
    }

    fn get_sandbox(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM sandbox WHERE thread_id = {}",
                sql_quote(&thread_id)
            );
            let rows = self.sql(&query).await?;
            rows.first().map(row_to_sandbox).transpose()
        })
    }

    fn get_sandbox_by_store(
        &self,
        store_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>> {
        let store_id = store_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM sandbox WHERE store_id = {}",
                sql_quote(&store_id)
            );
            let rows = self.sql(&query).await?;
            rows.first().map(row_to_sandbox).transpose()
        })
    }

    fn list_children(
        &self,
        parent_thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>> {
        let parent_thread_id = parent_thread_id.to_owned();
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM sandbox").await?;
            let mut out = Vec::new();
            for row in &rows {
                let rec = row_to_sandbox(row)?;
                if rec.parent_thread_id.as_deref() == Some(parent_thread_id.as_str()) {
                    out.push(rec);
                }
            }
            Ok(out)
        })
    }

    fn upsert_sandbox(
        &self,
        record: SandboxRecord,
    ) -> BoxFuture<'_, Result<SandboxRecord, StoreError>> {
        Box::pin(async move {
            let secrets_json = record
                .secrets
                .as_ref()
                .map(|s| serde_json::to_string(s))
                .transpose()?;
            let args = json!([
                record.thread_id,
                record.sandbox_name,
                record.store_id,
                record.core_port.get(),
                record.core_url,
                record.core_token,
                sats_opt(record.parent_thread_id.clone()),
                sats_opt(record.environment_id.clone()),
                sats_opt(secrets_json),
                record.allow_mac,
                record.gpu_attached,
                record.desired_state.to_sats_json(),
                record.lifecycle.to_sats_json(),
                record.generation,
            ]);
            self.call_reducer("upsert_sandbox", args).await?;
            Ok(record)
        })
    }

    fn update_sandbox_state(
        &self,
        thread_id: &str,
        desired_state: DesiredSandboxState,
        lifecycle: SandboxLifecycle,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let args = json!([
                thread_id,
                desired_state.to_sats_json(),
                lifecycle.to_sats_json()
            ]);
            self.call_reducer("update_sandbox_state", args).await?;
            Ok(())
        })
    }

    fn delete_sandbox(&self, thread_id: &str) -> BoxFuture<'_, Result<bool, StoreError>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let existed = self.get_sandbox(&thread_id).await?.is_some();
            if existed {
                self.call_reducer("delete_sandbox", json!([thread_id]))
                    .await?;
            }
            Ok(existed)
        })
    }

    fn put_history_chunk(
        &self,
        chunk: HistoryChunk,
        _if_none_match_star: bool,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            let args = json!([
                chunk.chunk_key,
                chunk.store_id,
                chunk.session_id,
                chunk.first_seq,
                chunk.last_seq,
                chunk.gzip_bytes,
            ]);
            self.call_reducer("put_history_chunk", args).await?;
            Ok(())
        })
    }

    fn list_history_chunks(
        &self,
        store_id: &str,
        session_id: &str,
    ) -> BoxFuture<'_, Result<Vec<HistoryChunk>, StoreError>> {
        let store_id = store_id.to_owned();
        let session_id = session_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM history_chunk WHERE store_id = {} AND session_id = {}",
                sql_quote(&store_id),
                sql_quote(&session_id)
            );
            let rows = self.sql(&query).await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                out.push(row_to_chunk(row)?);
            }
            Ok(out)
        })
    }

    fn enqueue_relay(
        &self,
        from_thread_id: &str,
        to_thread_id: &str,
        request_id: &str,
        action: RelayAction,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<Option<u64>, StoreError>> {
        let from_thread_id = from_thread_id.to_owned();
        let to_thread_id = to_thread_id.to_owned();
        let request_id = request_id.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
            self.call_reducer(
                "enqueue_relay",
                json!([
                    from_thread_id,
                    to_thread_id,
                    request_id,
                    action.to_sats_json(),
                    payload_json
                ]),
            )
            .await?;
            let query = format!(
                "SELECT id FROM relay_message WHERE request_id = {}",
                sql_quote(&request_id)
            );
            let rows = self.sql(&query).await?;
            Ok(rows.iter().filter_map(|r| row_u64(r, "id")).max())
        })
    }

    fn ack_relay(
        &self,
        id: u64,
        delivery: RelayDeliveryState,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.call_reducer("ack_relay", json!([id, delivery.to_sats_json()]))
                .await?;
            Ok(())
        })
    }

    fn list_loops(&self) -> BoxFuture<'_, Result<Vec<LoopRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM automation_loop").await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                out.push(row_to_loop(row)?);
            }
            Ok(out)
        })
    }

    fn get_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<Option<LoopRecord>, StoreError>> {
        let loop_id = loop_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM automation_loop WHERE loop_id = {}",
                sql_quote(&loop_id)
            );
            let rows = self.sql(&query).await?;
            rows.first().map(row_to_loop).transpose()
        })
    }

    fn upsert_loop(&self, record: LoopRecord) -> BoxFuture<'_, Result<LoopRecord, StoreError>> {
        Box::pin(async move {
            record.mode.validate()?;
            let schedule_json = serde_json::to_string(&record.schedule)?;
            let payload_json = serde_json::to_string(&record.payload)?;
            let args = json!([
                record.id,
                record.project_id,
                record.name,
                schedule_json,
                payload_json,
                record.mode.to_sats_json(),
            ]);
            self.call_reducer("upsert_loop", args).await?;
            Ok(record)
        })
    }

    fn delete_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<bool, StoreError>> {
        let loop_id = loop_id.to_owned();
        Box::pin(async move {
            let existed = self.get_loop(&loop_id).await?.is_some();
            if existed {
                self.call_reducer("delete_loop", json!([loop_id])).await?;
            }
            Ok(existed)
        })
    }

    fn list_pending_loop_runs(&self) -> BoxFuture<'_, Result<Vec<LoopOutboxItem>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM loop_run_outbox").await?;
            let mut out = Vec::new();
            for row in &rows {
                let item = row_to_outbox(row)?;
                if item.state.is_pending() {
                    out.push(item);
                }
            }
            Ok(out)
        })
    }

    fn ack_loop_run(
        &self,
        id: u64,
        next_state: LoopRunState,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.call_reducer("ack_loop_run", json!([id, next_state.to_sats_json()]))
                .await?;
            Ok(())
        })
    }

    fn append_diagnostic(
        &self,
        store_id: &str,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let store_id = store_id.to_owned();
        let kind = kind.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
            self.call_reducer("append_diagnostic", json!([store_id, kind, payload_json]))
                .await?;
            Ok(())
        })
    }

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, name, repo_url, default_branch, created_at_ms, updated_at_ms FROM project")
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(id) = row_str(&row, "id") else {
                    continue;
                };
                out.push(ProjectRecord {
                    id,
                    name: row_str(&row, "name").unwrap_or_default(),
                    repo_url: row_str(&row, "repo_url"),
                    default_branch: row_str(&row, "default_branch"),
                    created_at_ms: row_i64(&row, "created_at_ms").unwrap_or(0),
                    updated_at_ms: row_i64(&row, "updated_at_ms").unwrap_or(0),
                });
            }
            Ok(out)
        })
    }

    fn upsert_project(&self, record: ProjectRecord) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.call_reducer(
                "upsert_project",
                json!([
                    record.id,
                    record.name,
                    sats_opt(record.repo_url),
                    sats_opt(record.default_branch)
                ]),
            )
            .await?;
            Ok(())
        })
    }

    fn list_threads(&self) -> BoxFuture<'_, Result<Vec<ThreadRowRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, project_id, title, status, parent_thread_id, sandbox_thread_id, created_at_ms, updated_at_ms FROM thread_row")
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(id) = row_str(&row, "id") else {
                    continue;
                };
                let status = row
                    .get("status")
                    .map(ThreadLifecycleState::from_sats_json)
                    .transpose()?
                    .unwrap_or(ThreadLifecycleState::Idle);
                out.push(ThreadRowRecord {
                    id,
                    project_id: row_str(&row, "project_id").unwrap_or_default(),
                    title: row_str(&row, "title"),
                    status,
                    parent_thread_id: row_str(&row, "parent_thread_id"),
                    sandbox_thread_id: row_str(&row, "sandbox_thread_id"),
                    created_at_ms: row_i64(&row, "created_at_ms").unwrap_or(0),
                    updated_at_ms: row_i64(&row, "updated_at_ms").unwrap_or(0),
                });
            }
            Ok(out)
        })
    }

    fn upsert_thread_row(&self, record: ThreadRowRecord) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.call_reducer(
                "upsert_thread_row",
                json!([
                    record.id,
                    record.project_id,
                    sats_opt(record.title),
                    record.status.to_sats_json(),
                    sats_opt(record.parent_thread_id),
                    sats_opt(record.sandbox_thread_id)
                ]),
            )
            .await?;
            Ok(())
        })
    }

    fn list_thread_events(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<ThreadEventRecord>, StoreError>> {
        let tid = thread_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT id, thread_id, sequence, kind, payload_json, created_at_ms FROM thread_event WHERE thread_id = {}",
                sql_quote(&tid)
            );
            let rows = self.sql(&query).await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(id) = row_u64(&row, "id") else {
                    continue;
                };
                out.push(ThreadEventRecord {
                    id,
                    thread_id: row_str(&row, "thread_id").unwrap_or_else(|| tid.clone()),
                    sequence: row_u64(&row, "sequence").unwrap_or(0),
                    kind: row_str(&row, "kind").unwrap_or_default(),
                    payload_json: row_str(&row, "payload_json").unwrap_or_else(|| "{}".to_owned()),
                    created_at_ms: row_i64(&row, "created_at_ms").unwrap_or(0),
                });
            }
            out.sort_by_key(|e| e.sequence);
            Ok(out)
        })
    }

    fn append_thread_event(
        &self,
        thread_id: &str,
        sequence: u64,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let thread_id = thread_id.to_owned();
        let kind = kind.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
            self.call_reducer(
                "append_thread_event",
                json!([thread_id, sequence, kind, payload_json]),
            )
            .await?;
            Ok(())
        })
    }

    fn list_environments(&self) -> BoxFuture<'_, Result<Vec<EnvironmentRowRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, project_id, host_id, name, branch_name, is_worktree, owner_thread_id, lifecycle, created_at_ms, updated_at_ms FROM environment_row")
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(id) = row_str(&row, "id") else {
                    continue;
                };
                let lifecycle = row
                    .get("lifecycle")
                    .map(EnvironmentLifecycle::from_sats_json)
                    .transpose()?
                    .unwrap_or(EnvironmentLifecycle::Provisioning);
                out.push(EnvironmentRowRecord {
                    id,
                    project_id: row_str(&row, "project_id").unwrap_or_default(),
                    host_id: row_str(&row, "host_id").unwrap_or_default(),
                    name: row_str(&row, "name"),
                    branch_name: row_str(&row, "branch_name"),
                    is_worktree: row_bool(&row, "is_worktree").unwrap_or(false),
                    owner_thread_id: row_str(&row, "owner_thread_id"),
                    lifecycle,
                    created_at_ms: row_i64(&row, "created_at_ms").unwrap_or(0),
                    updated_at_ms: row_i64(&row, "updated_at_ms").unwrap_or(0),
                });
            }
            Ok(out)
        })
    }

    fn upsert_environment(
        &self,
        record: EnvironmentRowRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            record.lifecycle.validate()?;
            self.call_reducer(
                "upsert_environment",
                json!([
                    record.id,
                    record.project_id,
                    record.host_id,
                    sats_opt(record.name),
                    sats_opt(record.branch_name),
                    record.is_worktree,
                    sats_opt(record.owner_thread_id),
                    record.lifecycle.to_sats_json()
                ]),
            )
            .await?;
            Ok(())
        })
    }

    fn list_queued_messages(&self) -> BoxFuture<'_, Result<Vec<QueuedMessageRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, thread_id, content, sender_thread_id, model, sort_key, send_at_ms, state, created_at_ms, updated_at_ms FROM queued_message")
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(id) = row_str(&row, "id") else {
                    continue;
                };
                let state = row
                    .get("state")
                    .map(QueuedMessageState::from_sats_json)
                    .transpose()?
                    .unwrap_or(QueuedMessageState::Waiting(None));
                out.push(QueuedMessageRecord {
                    id,
                    thread_id: row_str(&row, "thread_id").unwrap_or_default(),
                    content: row_str(&row, "content").unwrap_or_default(),
                    sender_thread_id: row_str(&row, "sender_thread_id"),
                    model: row_str(&row, "model").unwrap_or_default(),
                    sort_key: row_str(&row, "sort_key").unwrap_or_default(),
                    send_at_ms: row_i64(&row, "send_at_ms"),
                    state,
                    created_at_ms: row_i64(&row, "created_at_ms").unwrap_or(0),
                    updated_at_ms: row_i64(&row, "updated_at_ms").unwrap_or(0),
                });
            }
            Ok(out)
        })
    }

    fn upsert_queued_message(
        &self,
        record: QueuedMessageRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            record.state.validate()?;
            self.call_reducer(
                "upsert_queued_message",
                json!([
                    record.id,
                    record.thread_id,
                    record.content,
                    sats_opt(record.sender_thread_id),
                    record.model,
                    record.sort_key,
                    sats_opt(record.send_at_ms),
                    record.state.to_sats_json()
                ]),
            )
            .await?;
            Ok(())
        })
    }

    fn list_interactions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<PendingInteractionRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, thread_id, origin_kind, provider_id, plugin_id, payload_json, state, expires_at_ms, created_at_ms, updated_at_ms FROM pending_interaction")
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(id) = row_str(&row, "id") else {
                    continue;
                };
                let state = row
                    .get("state")
                    .map(InteractionState::from_sats_json)
                    .transpose()?
                    .unwrap_or(InteractionState::Pending);
                out.push(PendingInteractionRecord {
                    id,
                    thread_id: row_str(&row, "thread_id").unwrap_or_default(),
                    origin_kind: row_str(&row, "origin_kind").unwrap_or_else(|| "provider".to_owned()),
                    provider_id: row_str(&row, "provider_id"),
                    plugin_id: row_str(&row, "plugin_id"),
                    payload_json: row_str(&row, "payload_json").unwrap_or_else(|| "{}".to_owned()),
                    state,
                    expires_at_ms: row_i64(&row, "expires_at_ms"),
                    created_at_ms: row_i64(&row, "created_at_ms").unwrap_or(0),
                    updated_at_ms: row_i64(&row, "updated_at_ms").unwrap_or(0),
                });
            }
            Ok(out)
        })
    }

    fn upsert_interaction(
        &self,
        record: PendingInteractionRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            record.state.validate()?;
            self.call_reducer(
                "upsert_interaction",
                json!([
                    record.id,
                    record.thread_id,
                    record.origin_kind,
                    sats_opt(record.provider_id),
                    sats_opt(record.plugin_id),
                    record.payload_json,
                    record.state.to_sats_json(),
                    sats_opt(record.expires_at_ms)
                ]),
            )
            .await?;
            Ok(())
        })
    }

    fn list_cloud_commands(&self) -> BoxFuture<'_, Result<Vec<CloudCommandRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, thread_id, kind, input_json, state, created_at_ms, updated_at_ms FROM cloud_command")
                .await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Some(id) = row_str(&row, "id") else {
                    continue;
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
                out.push(CloudCommandRecord {
                    id,
                    thread_id: row_str(&row, "thread_id").unwrap_or_default(),
                    kind,
                    input_json: row_str(&row, "input_json").unwrap_or_else(|| "{}".to_owned()),
                    state,
                    created_at_ms: row_i64(&row, "created_at_ms").unwrap_or(0),
                    updated_at_ms: row_i64(&row, "updated_at_ms").unwrap_or(0),
                });
            }
            Ok(out)
        })
    }

    fn upsert_cloud_command(
        &self,
        record: CloudCommandRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            record.state.validate()?;
            self.call_reducer(
                "upsert_cloud_command",
                json!([
                    record.id,
                    record.thread_id,
                    record.kind.to_sats_json(),
                    record.input_json,
                    record.state.to_sats_json()
                ]),
            )
            .await?;
            Ok(())
        })
    }
}

#[derive(Default)]
struct MemoryData {
    config: BTreeMap<String, String>,
    env_secrets: BTreeMap<String, String>,
    logins: BTreeMap<String, Value>,
    sandboxes: BTreeMap<String, SandboxRecord>,
    chunks: BTreeMap<String, HistoryChunk>,
    relays: Vec<RelayMessageRecord>,
    next_relay_id: u64,
    loops: BTreeMap<String, LoopRecord>,
    outbox: Vec<LoopOutboxItem>,
    next_outbox_id: u64,
    diagnostics: Vec<(String, String, String)>,
    projects: BTreeMap<String, ProjectRecord>,
    threads: BTreeMap<String, ThreadRowRecord>,
    thread_events: Vec<ThreadEventRecord>,
    next_thread_event_id: u64,
    environments: BTreeMap<String, EnvironmentRowRecord>,
    queued_messages: BTreeMap<String, QueuedMessageRecord>,
    interactions: BTreeMap<String, PendingInteractionRecord>,
    cloud_commands: BTreeMap<String, CloudCommandRecord>,
}

/// In-memory `StateStore` for standalone unit and router tests.
#[derive(Clone, Default)]
pub struct MemoryStore {
    inner: Arc<RwLock<MemoryData>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_outbox(&self, loop_id: impl Into<String>, payload_json: impl Into<String>) -> u64 {
        let mut data = self.inner.write().unwrap();
        data.next_outbox_id += 1;
        let id = data.next_outbox_id;
        data.outbox.push(LoopOutboxItem {
            id,
            loop_id: loop_id.into(),
            fired_at_ms: now_ms(),
            payload_json: payload_json.into(),
            state: LoopRunState::Pending,
        });
        id
    }

    pub fn outbox_items(&self) -> Vec<LoopOutboxItem> {
        self.inner.read().unwrap().outbox.clone()
    }

    pub fn relay_messages(&self) -> Vec<RelayMessageRecord> {
        self.inner.read().unwrap().relays.clone()
    }

    pub fn diagnostics(&self) -> Vec<(String, String, String)> {
        self.inner.read().unwrap().diagnostics.clone()
    }
}

impl StateStore for MemoryStore {
    fn get_config(&self, key: &str) -> BoxFuture<'_, Result<Option<String>, StoreError>> {
        let val = self.inner.read().unwrap().config.get(key).cloned();
        Box::pin(async move { Ok(val) })
    }

    fn set_config(&self, key: &str, value_json: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        self.inner
            .write()
            .unwrap()
            .config
            .insert(key.to_owned(), value_json.to_owned());
        Box::pin(async move { Ok(()) })
    }

    fn list_env_secrets(&self) -> BoxFuture<'_, Result<BTreeMap<String, String>, StoreError>> {
        let val = self.inner.read().unwrap().env_secrets.clone();
        Box::pin(async move { Ok(val) })
    }

    fn set_env_secret(&self, key: &str, value: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        self.inner
            .write()
            .unwrap()
            .env_secrets
            .insert(key.to_owned(), value.to_owned());
        Box::pin(async move { Ok(()) })
    }

    fn delete_env_secret(&self, key: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        self.inner.write().unwrap().env_secrets.remove(key);
        Box::pin(async move { Ok(()) })
    }

    fn list_logins(&self) -> BoxFuture<'_, Result<BTreeMap<String, Value>, StoreError>> {
        let val = self.inner.read().unwrap().logins.clone();
        Box::pin(async move { Ok(val) })
    }

    fn set_login(&self, name: &str, payload_json: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let val = serde_json::from_str(payload_json)
            .unwrap_or_else(|_| Value::String(payload_json.to_owned()));
        self.inner
            .write()
            .unwrap()
            .logins
            .insert(name.to_owned(), val);
        Box::pin(async move { Ok(()) })
    }

    fn delete_login(&self, name: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        self.inner.write().unwrap().logins.remove(name);
        Box::pin(async move { Ok(()) })
    }

    fn list_sandboxes(&self) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .sandboxes
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn get_sandbox(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>> {
        let val = self.inner.read().unwrap().sandboxes.get(thread_id).cloned();
        Box::pin(async move { Ok(val) })
    }

    fn get_sandbox_by_store(
        &self,
        store_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .sandboxes
            .values()
            .find(|s| s.store_id == store_id)
            .cloned();
        Box::pin(async move { Ok(val) })
    }

    fn list_children(
        &self,
        parent_thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .sandboxes
            .values()
            .filter(|s| s.parent_thread_id.as_deref() == Some(parent_thread_id))
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_sandbox(
        &self,
        mut record: SandboxRecord,
    ) -> BoxFuture<'_, Result<SandboxRecord, StoreError>> {
        let res = {
            let mut data = self.inner.write().unwrap();
            if let Some(existing) = data.sandboxes.get(&record.thread_id) {
                match existing.lifecycle.clone().transition(record.lifecycle.clone()) {
                    Ok(valid) => record.lifecycle = valid,
                    Err(err) => return Box::pin(async move { Err(StoreError::InvalidState(err)) }),
                }
            }
            data.sandboxes.insert(record.thread_id.clone(), record.clone());
            Ok(record)
        };
        Box::pin(async move { res })
    }

    fn update_sandbox_state(
        &self,
        thread_id: &str,
        desired_state: DesiredSandboxState,
        lifecycle: SandboxLifecycle,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let res = {
            let mut data = self.inner.write().unwrap();
            let Some(rec) = data.sandboxes.get_mut(thread_id) else {
                return Box::pin(async move {
                    Err(StoreError::Decode("sandbox_not_found".to_owned()))
                });
            };
            match rec.lifecycle.clone().transition(lifecycle) {
                Ok(valid) => {
                    rec.desired_state = desired_state;
                    rec.lifecycle = valid;
                    rec.updated_at_ms = now_ms();
                    Ok(())
                }
                Err(err) => Err(StoreError::InvalidState(err)),
            }
        };
        Box::pin(async move { res })
    }

    fn delete_sandbox(&self, thread_id: &str) -> BoxFuture<'_, Result<bool, StoreError>> {
        let existed = self
            .inner
            .write()
            .unwrap()
            .sandboxes
            .remove(thread_id)
            .is_some();
        Box::pin(async move { Ok(existed) })
    }

    fn put_history_chunk(
        &self,
        chunk: HistoryChunk,
        if_none_match_star: bool,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let mut data = self.inner.write().unwrap();
        if if_none_match_star && data.chunks.contains_key(&chunk.chunk_key) {
            let key = chunk.chunk_key;
            return Box::pin(async move { Err(StoreError::ChunkExists(key)) });
        }
        data.chunks.insert(chunk.chunk_key.clone(), chunk);
        Box::pin(async move { Ok(()) })
    }

    fn list_history_chunks(
        &self,
        store_id: &str,
        session_id: &str,
    ) -> BoxFuture<'_, Result<Vec<HistoryChunk>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .chunks
            .values()
            .filter(|c| c.store_id == store_id && c.session_id == session_id)
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn enqueue_relay(
        &self,
        from_thread_id: &str,
        to_thread_id: &str,
        request_id: &str,
        action: RelayAction,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<Option<u64>, StoreError>> {
        let mut data = self.inner.write().unwrap();
        data.next_relay_id += 1;
        let id = data.next_relay_id;
        data.relays.push(RelayMessageRecord {
            id,
            from_thread_id: from_thread_id.to_owned(),
            to_thread_id: to_thread_id.to_owned(),
            request_id: request_id.to_owned(),
            action,
            payload_json: payload_json.to_owned(),
            delivery: RelayDeliveryState::Pending,
        });
        Box::pin(async move { Ok(Some(id)) })
    }

    fn ack_relay(
        &self,
        id: u64,
        delivery: RelayDeliveryState,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let res = {
            let mut data = self.inner.write().unwrap();
            let Some(item) = data.relays.iter_mut().find(|r| r.id == id) else {
                return Box::pin(async move {
                    Err(StoreError::Decode("relay_not_found".to_owned()))
                });
            };
            match item.delivery.clone().transition(delivery) {
                Ok(next) => {
                    item.delivery = next;
                    Ok(())
                }
                Err(err) => Err(StoreError::InvalidState(err)),
            }
        };
        Box::pin(async move { res })
    }

    fn list_loops(&self) -> BoxFuture<'_, Result<Vec<LoopRecord>, StoreError>> {
        let val = self.inner.read().unwrap().loops.values().cloned().collect();
        Box::pin(async move { Ok(val) })
    }

    fn get_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<Option<LoopRecord>, StoreError>> {
        let val = self.inner.read().unwrap().loops.get(loop_id).cloned();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_loop(&self, record: LoopRecord) -> BoxFuture<'_, Result<LoopRecord, StoreError>> {
        if let Err(err) = record.mode.validate() {
            return Box::pin(async move { Err(StoreError::InvalidState(err)) });
        }
        self.inner
            .write()
            .unwrap()
            .loops
            .insert(record.id.clone(), record.clone());
        Box::pin(async move { Ok(record) })
    }

    fn delete_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<bool, StoreError>> {
        let existed = self.inner.write().unwrap().loops.remove(loop_id).is_some();
        Box::pin(async move { Ok(existed) })
    }

    fn list_pending_loop_runs(&self) -> BoxFuture<'_, Result<Vec<LoopOutboxItem>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .outbox
            .iter()
            .filter(|i| i.state.is_pending())
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn ack_loop_run(
        &self,
        id: u64,
        next_state: LoopRunState,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let res = {
            let mut data = self.inner.write().unwrap();
            let Some(item) = data.outbox.iter_mut().find(|i| i.id == id) else {
                return Box::pin(async move {
                    Err(StoreError::Decode("loop_run_not_found".to_owned()))
                });
            };
            match item.state.clone().transition(next_state) {
                Ok(valid) => {
                    item.state = valid;
                    Ok(())
                }
                Err(err) => Err(StoreError::InvalidState(err)),
            }
        };
        Box::pin(async move { res })
    }

    fn append_diagnostic(
        &self,
        store_id: &str,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        self.inner.write().unwrap().diagnostics.push((
            store_id.to_owned(),
            kind.to_owned(),
            payload_json.to_owned(),
        ));
        Box::pin(async move { Ok(()) })
    }

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StoreError>> {
        let val = self.inner.read().unwrap().projects.values().cloned().collect();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_project(&self, record: ProjectRecord) -> BoxFuture<'_, Result<(), StoreError>> {
        let now = now_ms();
        let mut data = self.inner.write().unwrap();
        let created_at_ms = data
            .projects
            .get(&record.id)
            .map(|p| p.created_at_ms)
            .unwrap_or(now);
        data.projects.insert(
            record.id.clone(),
            ProjectRecord {
                created_at_ms,
                updated_at_ms: now,
                ..record
            },
        );
        Box::pin(async move { Ok(()) })
    }

    fn list_threads(&self) -> BoxFuture<'_, Result<Vec<ThreadRowRecord>, StoreError>> {
        let val = self.inner.read().unwrap().threads.values().cloned().collect();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_thread_row(&self, record: ThreadRowRecord) -> BoxFuture<'_, Result<(), StoreError>> {
        let now = now_ms();
        let res = {
            let mut data = self.inner.write().unwrap();
            let created_at_ms = if let Some(existing) = data.threads.get(&record.id) {
                if let Err(err) = existing.status.transition(record.status) {
                    return Box::pin(async move { Err(StoreError::InvalidState(err)) });
                }
                existing.created_at_ms
            } else {
                now
            };
            data.threads.insert(
                record.id.clone(),
                ThreadRowRecord {
                    created_at_ms,
                    updated_at_ms: now,
                    ..record
                },
            );
            Ok(())
        };
        Box::pin(async move { res })
    }

    fn list_thread_events(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<ThreadEventRecord>, StoreError>> {
        let mut val: Vec<ThreadEventRecord> = self
            .inner
            .read()
            .unwrap()
            .thread_events
            .iter()
            .filter(|e| e.thread_id == thread_id)
            .cloned()
            .collect();
        val.sort_by_key(|e| e.sequence);
        Box::pin(async move { Ok(val) })
    }

    fn append_thread_event(
        &self,
        thread_id: &str,
        sequence: u64,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let mut data = self.inner.write().unwrap();
        if data
            .thread_events
            .iter()
            .any(|e| e.thread_id == thread_id && e.sequence == sequence)
        {
            return Box::pin(async move { Ok(()) });
        }
        data.next_thread_event_id += 1;
        let id = data.next_thread_event_id;
        data.thread_events.push(ThreadEventRecord {
            id,
            thread_id: thread_id.to_owned(),
            sequence,
            kind: kind.to_owned(),
            payload_json: payload_json.to_owned(),
            created_at_ms: now_ms(),
        });
        Box::pin(async move { Ok(()) })
    }

    fn list_environments(&self) -> BoxFuture<'_, Result<Vec<EnvironmentRowRecord>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .environments
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_environment(
        &self,
        record: EnvironmentRowRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let now = now_ms();
        let res = (|| {
            record.lifecycle.validate()?;
            let mut data = self.inner.write().unwrap();
            let (created_at_ms, next_lifecycle) = if let Some(existing) = data.environments.get(&record.id) {
                let next = existing.lifecycle.clone().transition(record.lifecycle)?;
                (existing.created_at_ms, next)
            } else {
                (now, record.lifecycle)
            };
            data.environments.insert(
                record.id.clone(),
                EnvironmentRowRecord {
                    lifecycle: next_lifecycle,
                    created_at_ms,
                    updated_at_ms: now,
                    ..record
                },
            );
            Ok(())
        })();
        Box::pin(async move { res })
    }

    fn list_queued_messages(&self) -> BoxFuture<'_, Result<Vec<QueuedMessageRecord>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .queued_messages
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_queued_message(
        &self,
        record: QueuedMessageRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let now = now_ms();
        let res = (|| {
            record.state.validate()?;
            let mut data = self.inner.write().unwrap();
            let (created_at_ms, next_state) = if let Some(existing) = data.queued_messages.get(&record.id) {
                let next = existing.state.clone().transition(record.state)?;
                (existing.created_at_ms, next)
            } else {
                (now, record.state)
            };
            data.queued_messages.insert(
                record.id.clone(),
                QueuedMessageRecord {
                    state: next_state,
                    created_at_ms,
                    updated_at_ms: now,
                    ..record
                },
            );
            Ok(())
        })();
        Box::pin(async move { res })
    }

    fn list_interactions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<PendingInteractionRecord>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .interactions
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_interaction(
        &self,
        record: PendingInteractionRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let now = now_ms();
        let res = (|| {
            record.state.validate()?;
            let mut data = self.inner.write().unwrap();
            let (created_at_ms, next_state) = if let Some(existing) = data.interactions.get(&record.id) {
                let next = existing.state.clone().transition(record.state)?;
                (existing.created_at_ms, next)
            } else {
                (now, record.state)
            };
            data.interactions.insert(
                record.id.clone(),
                PendingInteractionRecord {
                    state: next_state,
                    created_at_ms,
                    updated_at_ms: now,
                    ..record
                },
            );
            Ok(())
        })();
        Box::pin(async move { res })
    }

    fn list_cloud_commands(&self) -> BoxFuture<'_, Result<Vec<CloudCommandRecord>, StoreError>> {
        let val = self
            .inner
            .read()
            .unwrap()
            .cloud_commands
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(val) })
    }

    fn upsert_cloud_command(
        &self,
        record: CloudCommandRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let now = now_ms();
        let res = (|| {
            record.state.validate()?;
            let mut data = self.inner.write().unwrap();
            let (created_at_ms, next_state) = if let Some(existing) = data.cloud_commands.get(&record.id) {
                let next = existing.state.clone().transition(record.state)?;
                (existing.created_at_ms, next)
            } else {
                (now, record.state)
            };
            data.cloud_commands.insert(
                record.id.clone(),
                CloudCommandRecord {
                    state: next_state,
                    created_at_ms,
                    updated_at_ms: now,
                    ..record
                },
            );
            Ok(())
        })();
        Box::pin(async move { res })
    }
}
