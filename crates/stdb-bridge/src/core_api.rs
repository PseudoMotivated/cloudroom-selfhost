use crate::AppState;
use crate::auth::{VerifiedCoreSandbox, authenticate_core};
use crate::stdb_client::{HistoryChunk, LoopRecord, SandboxRecord, StoreError, now_ms};
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::{
    DesiredSandboxState, LoopKind, LoopMode, RelayAction, RelayDeliveryState, SandboxLifecycle,
};
use flate2::read::GzDecoder;
use http::{HeaderMap, Method, StatusCode};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_UPLOAD_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Must match `core/src/session/relay.rs` `PARENT_ON_COMPUTER` verbatim.
pub const PARENT_ON_COMPUTER: &str = "Not delivered: your parent runs on the user's computer, which this message can't reach. It still gets your reply when this turn ends.";
/// Must match `core/src/session/relay.rs` `PARENT_BUSY` verbatim.
pub const PARENT_BUSY: &str = "The other thread's Cloudroom is busy or updating. Try again shortly.";
/// Matches `core/src/session/thread.rs` `NO_SESSION`.
pub const NO_SESSION: &str = "It has no agent session yet: its setup is still running, or it failed.";

const UNSUPPORTED_SAAS_OPS: &[&str] = &[
    "hosting",
    "storage",
    "connectors",
    "snippets",
    "mac",
    "limit",
    "child",
    "launch",
];

/// Explicit resolution of a cross-sandbox relay target.
enum RelayTarget {
    Sandbox {
        record: Box<SandboxRecord>,
        is_parent: bool,
    },
    MissingParent,
    MissingTarget,
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn empty_response(status: StatusCode) -> Response {
    status.into_response()
}

pub fn sanitize_segment(segment: &str) -> Option<&str> {
    if segment.is_empty() || segment == "." || segment == ".." {
        return None;
    }
    if segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        Some(segment)
    } else {
        None
    }
}

pub fn parse_chunk_filename(filename: &str) -> Option<(u64, u64)> {
    let stem = filename.strip_suffix(".jsonl.gz")?;
    let (first_s, last_s) = stem.split_once('-')?;
    if first_s.is_empty()
        || first_s.len() > 20
        || last_s.is_empty()
        || last_s.len() > 20
        || !first_s.bytes().all(|b| b.is_ascii_digit())
        || !last_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let first: u64 = first_s.parse().ok()?;
    let last: u64 = last_s.parse().ok()?;
    if first > last {
        return None;
    }
    Some((first, last))
}

pub fn format_chunk_filename(first: u64, last: u64) -> String {
    format!("{first:020}-{last:020}.jsonl.gz")
}

pub fn is_valid_thread_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("thr_").or_else(|| id.strip_prefix("sbx_")) else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 60
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

pub async fn handle_file_upload(
    State(state): State<Arc<AppState>>,
    Path((store, session, file)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if method != Method::PUT {
        return json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "Method not allowed." }),
        );
    }

    let Some(safe_store) = sanitize_segment(&store) else {
        return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid file path." }));
    };
    let Some(safe_session) = sanitize_segment(&session) else {
        return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid file path." }));
    };
    let Some((first_seq, last_seq)) = parse_chunk_filename(&file) else {
        return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid file path." }));
    };

    match state.store.get_sandbox_by_store(safe_store).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return json_response(StatusCode::NOT_FOUND, json!({ "error": "Unknown store." }));
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    }

    let data = match to_bytes(body, MAX_UPLOAD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "Chunk too large." }),
            );
        }
    };

    let if_none_match_star = headers
        .get(http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim() == "*");

    let chunk = HistoryChunk {
        chunk_key: format!("{safe_store}/{safe_session}/{file}"),
        store_id: safe_store.to_owned(),
        session_id: safe_session.to_owned(),
        first_seq,
        last_seq,
        gzip_bytes: data.to_vec(),
    };

    match state
        .store
        .put_history_chunk(chunk, if_none_match_star)
        .await
    {
        Ok(()) => empty_response(StatusCode::OK),
        Err(StoreError::ChunkExists(_)) => empty_response(StatusCode::PRECONDITION_FAILED),
        Err(err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": err.to_string() }),
        ),
    }
}

fn decode_records(chunks: Vec<HistoryChunk>, after: u64, limit: usize) -> Result<(Vec<Value>, bool), String> {
    let mut sorted = chunks;
    sorted.sort_by(|a, b| {
        (a.first_seq, a.last_seq, &a.chunk_key).cmp(&(b.first_seq, b.last_seq, &b.chunk_key))
    });

    let mut found: BTreeMap<u64, Value> = BTreeMap::new();
    for chunk in sorted {
        let mut decoder = GzDecoder::new(chunk.gzip_bytes.as_slice());
        let mut text = String::new();
        decoder
            .read_to_string(&mut text)
            .map_err(|e| format!("failed to gunzip chunk {}: {e}", chunk.chunk_key))?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let record: Value = serde_json::from_str(line)
                .map_err(|e| format!("invalid JSONL record in {}: {e}", chunk.chunk_key))?;
            if let Some(seq) = record.get("sequence").and_then(Value::as_u64) {
                found.entry(seq).or_insert(record);
            }
        }
    }

    let safe_limit = limit.clamp(1, 10_000);
    let mut matched: Vec<Value> = found
        .into_iter()
        .filter(|(seq, _)| *seq > after)
        .map(|(_, rec)| rec)
        .collect();
    let more = matched.len() > safe_limit;
    matched.truncate(safe_limit);
    Ok((matched, more))
}

async fn resolve_relay_target(
    state: &AppState,
    sender: &SandboxRecord,
    action: RelayAction,
    obj: &Map<String, Value>,
) -> Result<RelayTarget, StoreError> {
    let is_report = action == RelayAction::Report;
    let explicit_thread = obj.get("thread").and_then(Value::as_str);
    let points_to_parent = is_report
        || obj.get("parent").and_then(Value::as_bool) == Some(true)
        || explicit_thread == Some("parent");
    let is_parent = points_to_parent
        || (sender.parent_thread_id.is_some()
            && sender.parent_thread_id.as_deref() == explicit_thread);

    let target_thread_id = if points_to_parent {
        sender.parent_thread_id.as_deref()
    } else {
        explicit_thread
    };

    let Some(target_thread_id) = target_thread_id else {
        return Ok(if is_parent {
            RelayTarget::MissingParent
        } else {
            RelayTarget::MissingTarget
        });
    };

    match state.store.get_sandbox(target_thread_id).await? {
        Some(record) => Ok(RelayTarget::Sandbox {
            record: Box::new(record),
            is_parent,
        }),
        None => Ok(if is_parent {
            RelayTarget::MissingParent
        } else {
            RelayTarget::MissingTarget
        }),
    }
}

async fn handle_relay(
    state: &AppState,
    verified: &VerifiedCoreSandbox,
    payload: &Value,
) -> (StatusCode, Value) {
    let sender = verified.record();
    let Some(obj) = payload.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid relay payload." }),
        );
    };
    let raw_action = obj.get("action").and_then(Value::as_str).unwrap_or("");
    let request_id = obj.get("request_id").and_then(Value::as_str).unwrap_or("");
    if raw_action.is_empty() || request_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing action or request_id." }),
        );
    }
    let Ok(action) = RelayAction::parse(raw_action) else {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown relay action." }),
        );
    };

    let (target, is_parent) = match resolve_relay_target(state, sender, action, obj).await {
        Ok(RelayTarget::Sandbox { record, is_parent }) => (*record, is_parent),
        Ok(RelayTarget::MissingParent) => {
            return (
                StatusCode::GONE,
                json!({
                    "error": if action == RelayAction::Tell {
                        PARENT_ON_COMPUTER
                    } else {
                        "Not delivered: target thread has no sandbox."
                    }
                }),
            );
        }
        Ok(RelayTarget::MissingTarget) => {
            return (
                StatusCode::GONE,
                json!({ "error": "Not delivered: target thread has no sandbox." }),
            );
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };

    // `thread pin` records the pin without waking the target sandbox.
    if !action.is_forwarded() {
        let diag = json!({
            "pinned": true,
            "request_id": request_id,
            "threadId": target.thread_id,
            "receivedAt": now_ms()
        });
        let _ = state
            .store
            .append_diagnostic(&target.store_id, "thread", &diag.to_string())
            .await;
        return (
            StatusCode::OK,
            json!({ "id": target.thread_id, "pinned": true }),
        );
    }

    let Some(target_session_id) = target.session_id().filter(|s| !s.is_empty()) else {
        return (StatusCode::CONFLICT, json!({ "error": NO_SESSION }));
    };

    let status = state
        .driver
        .status(&target.sandbox_name)
        .await
        .unwrap_or(SandboxState::Missing);
    if status == SandboxState::Missing {
        return (
            StatusCode::GONE,
            json!({
                "error": if is_parent && action == RelayAction::Tell {
                    PARENT_ON_COMPUTER
                } else {
                    "Not delivered: target sandbox is missing."
                }
            }),
        );
    }

    let mut woke = false;
    if status == SandboxState::Stopped {
        if let Err(err) = state.driver.start(&target.sandbox_name).await {
            return (
                StatusCode::BAD_GATEWAY,
                json!({ "error": format!("Could not wake target sandbox: {err}") }),
            );
        }
        let _ = state
            .store
            .update_sandbox_state(
                &target.thread_id,
                DesiredSandboxState::Running,
                SandboxLifecycle::Running(Some(target_session_id.to_owned())),
            )
            .await;
        woke = true;
    }

    let is_report = action == RelayAction::Report;
    // Strict body matching `Relayed` (#[serde(deny_unknown_fields)]) in core/src/session/relay.rs.
    let mut relayed = Map::new();
    relayed.insert("request_id".to_owned(), json!(request_id));
    relayed.insert("action".to_owned(), json!(action.as_str()));
    if let Some(text) = obj.get("text").and_then(Value::as_str) {
        relayed.insert("text".to_owned(), json!(text));
    }
    if let Some(target_req) = obj.get("target_request_id").and_then(Value::as_str) {
        relayed.insert("target_request_id".to_owned(), json!(target_req));
    }
    if is_report {
        relayed.insert("child".to_owned(), json!(sender.thread_id));
        for key in ["title", "state", "error", "reply"] {
            if let Some(val) = obj.get(key).and_then(Value::as_str) {
                relayed.insert(key.to_owned(), json!(val));
            }
        }
    }

    let relayed_json = Value::Object(relayed).to_string();
    let relay_id = state
        .store
        .enqueue_relay(
            &sender.thread_id,
            &target.thread_id,
            request_id,
            action,
            &relayed_json,
        )
        .await
        .ok()
        .flatten();

    let url = format!(
        "{}/v1/sessions/{}/relay",
        target.core_url.trim_end_matches('/'),
        percent_encode_segment(target_session_id)
    );
    let max_retries = if woke { state.wake_retry_count } else { 0 };
    let mut attempt = 0usize;

    let response = loop {
        let mut req = state
            .http
            .post(&url)
            .timeout(state.relay_timeout)
            .bearer_auth(&target.core_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if action == RelayAction::Tell && is_valid_thread_id(&sender.thread_id) {
            req = req.header("x-cloudroom-sender", &sender.thread_id);
        }
        if is_report && obj.get("background").and_then(Value::as_bool) == Some(true) {
            req = req.header("x-cloudroom-background", "1");
        }
        match req.body(relayed_json.clone()).send().await {
            Ok(resp) => break resp,
            Err(err) => {
                if attempt < max_retries && !err.is_timeout() {
                    attempt += 1;
                    let delay_ms = (state.wake_retry_delay.as_millis() as u64 * attempt as u64)
                        .min(500);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                let (http_status, message) = if err.is_connect() {
                    (StatusCode::SERVICE_UNAVAILABLE, PARENT_BUSY)
                } else {
                    (StatusCode::BAD_GATEWAY, "Could not reach target sandbox.")
                };
                if let Some(id) = relay_id {
                    let _ = state
                        .store
                        .ack_relay(id, RelayDeliveryState::Failed(message.to_owned()))
                        .await;
                }
                return (http_status, json!({ "error": message }));
            }
        }
    };

    let status_code =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let ok = response.status().is_success();
    let raw_body = response.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&raw_body).ok().filter(Value::is_object).unwrap_or_else(|| {
        if ok {
            json!({})
        } else {
            json!({ "error": "Target sandbox returned an invalid response." })
        }
    });

    if let Some(id) = relay_id {
        let delivery = if ok {
            RelayDeliveryState::Delivered
        } else {
            let reason = parsed
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Target sandbox rejected relay.")
                .to_owned();
            RelayDeliveryState::Failed(reason)
        };
        let _ = state.store.ack_relay(id, delivery).await;
    }

    (status_code, parsed)
}

async fn handle_automation(
    state: &AppState,
    verified: &VerifiedCoreSandbox,
    payload: &Value,
) -> (StatusCode, Value) {
    let sandbox = verified.record();
    let Some(obj) = payload.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing automation action." }),
        );
    };
    let Some(action) = obj.get("action").and_then(Value::as_str) else {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing automation action." }),
        );
    };
    let now = now_ms();

    match action {
        "list" => match state.store.list_loops().await {
            Ok(loops) => {
                let automations: Vec<Value> = loops
                    .into_iter()
                    .map(|l| {
                        let kind = LoopKind::from_opt_str(l.payload.get("kind").and_then(Value::as_str));
                        json!({
                            "id": l.id,
                            "project_id": l.project_id,
                            "name": l.name,
                            "enabled": !l.mode.is_paused(),
                            "kind": kind.as_str(),
                            "schedule": l.schedule,
                            "agent": l.payload.get("agent").cloned().unwrap_or(Value::Null),
                            "thread_id": l.payload.get("thread_id").cloned().unwrap_or(Value::Null),
                            "created_at": l.created_at_ms,
                            "updated_at": l.updated_at_ms,
                            "last_run_at": l.last_run_at_ms
                        })
                    })
                    .collect();
                (StatusCode::OK, json!({ "automations": automations }))
            }
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            ),
        },
        "create" => {
            let id = Uuid::new_v4().to_string();
            let is_wake = (obj.get("at").and_then(Value::as_str).is_some()
                || obj.get("delay").and_then(Value::as_str).is_some())
                && obj.get("new_thread").and_then(Value::as_bool) != Some(true);
            let mut schedule = Map::new();
            for key in [
                "cron",
                "timezone",
                "at",
                "delay",
                "webhook",
                "if_changed",
                "backoff",
                "max_interval",
            ] {
                if let Some(v) = obj.get(key) {
                    schedule.insert(key.to_owned(), v.clone());
                }
            }
            let mut loop_payload = obj.clone();
            loop_payload.insert(
                "kind".to_owned(),
                json!(if is_wake { LoopKind::Wake } else { LoopKind::Loop }.as_str()),
            );
            loop_payload.insert("thread_id".to_owned(), json!(sandbox.thread_id));
            if obj.get("harness").and_then(Value::as_str).is_some()
                || obj.get("model").and_then(Value::as_str).is_some()
                || obj.get("reasoning").and_then(Value::as_str).is_some()
            {
                loop_payload.insert(
                    "agent".to_owned(),
                    json!({
                        "provider": obj.get("harness").cloned().unwrap_or(Value::Null),
                        "model": obj.get("model").cloned().unwrap_or(Value::Null),
                        "reasoning": obj.get("reasoning").cloned().unwrap_or(Value::Null)
                    }),
                );
            }
            let rec = LoopRecord {
                id: id.clone(),
                project_id: obj
                    .get("project_id")
                    .and_then(Value::as_str)
                    .unwrap_or(&sandbox.thread_id)
                    .to_owned(),
                name: obj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&id)
                    .to_owned(),
                schedule,
                payload: loop_payload,
                mode: LoopMode::from_parts(
                    false,
                    obj.get("interval_secs").and_then(Value::as_u64).unwrap_or(0),
                ),
                created_at_ms: now,
                updated_at_ms: now,
                last_run_at_ms: None,
            };
            match state.store.upsert_loop(rec).await {
                Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true })),
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                ),
            }
        }
        "report" => {
            let mut entry = obj.clone();
            entry.insert("threadId".to_owned(), json!(sandbox.thread_id));
            entry.insert("receivedAt".to_owned(), json!(now));
            match state
                .store
                .append_diagnostic(
                    &sandbox.store_id,
                    "loop-report",
                    &Value::Object(entry).to_string(),
                )
                .await
            {
                Ok(()) => (StatusCode::OK, json!({ "ok": true, "saved": true })),
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                ),
            }
        }
        "hook" | "wait_ci" => (
            StatusCode::NOT_IMPLEMENTED,
            json!({ "error": format!("Automation action '{action}' is not supported in self-hosted mode.") }),
        ),
        _ => {
            let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return (
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing automation id." }),
                );
            };
            let existing = match state.store.get_loop(id).await {
                Ok(Some(l)) => l,
                Ok(None) => {
                    return (
                        StatusCode::NOT_FOUND,
                        json!({ "error": "Automation not found." }),
                    );
                }
                Err(err) => {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": err.to_string() }),
                    );
                }
            };
            match action {
                "delete" => {
                    if LoopKind::from_opt_str(obj.get("kind").and_then(Value::as_str))
                        == LoopKind::Wake
                        && LoopKind::from_opt_str(
                            existing.payload.get("kind").and_then(Value::as_str),
                        ) != LoopKind::Wake
                    {
                        return (
                            StatusCode::NOT_FOUND,
                            json!({ "error": "Wake event not found." }),
                        );
                    }
                    match state.store.delete_loop(id).await {
                        Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true })),
                        Err(err) => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": err.to_string() }),
                        ),
                    }
                }
                "pause" => {
                    let mut next = existing;
                    next.mode = LoopMode::from_parts(true, next.mode.interval_secs());
                    next.updated_at_ms = now;
                    match state.store.upsert_loop(next).await {
                        Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true })),
                        Err(err) => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": err.to_string() }),
                        ),
                    }
                }
                "resume" => {
                    let mut next = existing;
                    next.mode = LoopMode::from_parts(false, next.mode.interval_secs());
                    next.updated_at_ms = now;
                    match state.store.upsert_loop(next).await {
                        Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true })),
                        Err(err) => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": err.to_string() }),
                        ),
                    }
                }
                "run" => {
                    let mut next = existing;
                    next.mode = LoopMode::from_parts(false, next.mode.interval_secs());
                    next.last_run_at_ms = Some(now);
                    next.updated_at_ms = now;
                    match state.store.upsert_loop(next).await {
                        Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true, "queued": true })),
                        Err(err) => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": err.to_string() }),
                        ),
                    }
                }
                "runs" => (StatusCode::OK, json!({ "id": id, "runs": [] })),
                "update" => {
                    let mut next = existing;
                    for key in [
                        "cron",
                        "timezone",
                        "at",
                        "delay",
                        "if_changed",
                        "backoff",
                        "max_interval",
                    ] {
                        if let Some(v) = obj.get(key) {
                            if v.is_null() {
                                next.schedule.remove(key);
                            } else {
                                next.schedule.insert(key.to_owned(), v.clone());
                            }
                        }
                    }
                    for (k, v) in obj {
                        next.payload.insert(k.clone(), v.clone());
                    }
                    if let Some(name) = obj.get("name").and_then(Value::as_str) {
                        next.name = name.to_owned();
                    }
                    next.updated_at_ms = now;
                    match state.store.upsert_loop(next).await {
                        Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true })),
                        Err(err) => (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": err.to_string() }),
                        ),
                    }
                }
                _ => (
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Unknown automation action." }),
                ),
            }
        }
    }
}

pub async fn handle_core_op(
    State(state): State<Arc<AppState>>,
    Path(op): Path<String>,
    method: Method,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    body: Body,
) -> Response {
    let verified = match authenticate_core(&headers, state.store.as_ref()).await {
        Ok(Some(sbx)) => sbx,
        Ok(None) => {
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "This Core is not signed in to Cloudroom." }),
            );
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };
    let sandbox = verified.record();

    if method == Method::GET && op == "records" {
        let session = query.get("session").map(String::as_str).unwrap_or("");
        let Some(safe_session) = sanitize_segment(session) else {
            return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid session." }));
        };
        let after: u64 = match query.get("after").map(String::as_str).unwrap_or("0").parse() {
            Ok(n) => n,
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid pagination parameters." }),
                );
            }
        };
        let limit: usize = match query
            .get("limit")
            .map(String::as_str)
            .unwrap_or("1000")
            .parse()
        {
            Ok(n) if n >= 1 => n,
            _ => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid pagination parameters." }),
                );
            }
        };
        let chunks = match state
            .store
            .list_history_chunks(&sandbox.store_id, safe_session)
            .await
        {
            Ok(c) => c,
            Err(err) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
        };
        return match decode_records(chunks, after, limit) {
            Ok((records, more)) => {
                json_response(StatusCode::OK, json!({ "records": records, "more": more }))
            }
            Err(err) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err })),
        };
    }

    if method == Method::GET && op == "children" {
        let include_archived = query.get("archived").map(String::as_str) == Some("1");
        let children: Vec<Value> = match state.store.list_children(&sandbox.thread_id).await {
            Ok(items) => items
                .into_iter()
                .map(|child| {
                    json!({
                        "id": child.thread_id,
                        "title": null,
                        "state": "running",
                        "parent": child.parent_thread_id
                    })
                })
                .collect(),
            Err(err) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
        };
        let mut resp = Map::new();
        resp.insert("thread".to_owned(), json!(sandbox.thread_id));
        if include_archived {
            resp.insert("archived".to_owned(), json!(false));
        }
        resp.insert("children".to_owned(), Value::Array(children));
        return json_response(StatusCode::OK, Value::Object(resp));
    }

    if UNSUPPORTED_SAAS_OPS.contains(&op.as_str()) {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Operation '{op}' is not supported in self-hosted mode.") }),
        );
    }

    if method != Method::POST {
        return json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "Method not allowed." }),
        );
    }

    let raw = match to_bytes(body, MAX_JSON_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "Request body too large." }),
            );
        }
    };
    let payload: Value = if raw.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid JSON body." }),
                );
            }
        }
    };

    match op.as_str() {
        "uploads" => {
            let Some(chunks) = payload.get("chunks").and_then(Value::as_array) else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid chunks payload." }),
                );
            };
            let Some(host) = headers.get(http::header::HOST).and_then(|v| v.to_str().ok()) else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing Host header." }),
                );
            };
            let proto = if headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.trim() == "https")
            {
                "https"
            } else {
                "http"
            };
            let mut uploads = Vec::with_capacity(chunks.len());
            for item in chunks {
                let Some(session) = item
                    .get("session")
                    .and_then(Value::as_str)
                    .and_then(sanitize_segment)
                else {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "Invalid chunk descriptor." }),
                    );
                };
                let Some(first) = item.get("first").and_then(Value::as_u64) else {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "Invalid chunk descriptor." }),
                    );
                };
                let Some(last) = item
                    .get("last")
                    .and_then(Value::as_u64)
                    .filter(|l| *l >= first)
                else {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "Invalid chunk descriptor." }),
                    );
                };
                let filename = format_chunk_filename(first, last);
                uploads.push(json!({
                    "url": format!(
                        "{proto}://{host}/files/{}/{}/{filename}",
                        percent_encode_segment(&sandbox.store_id),
                        percent_encode_segment(session)
                    )
                }));
            }
            json_response(StatusCode::OK, json!({ "uploads": uploads }))
        }
        "diagnostics" => {
            let Some(items) = payload.as_array() else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Expected a JSON array of diagnostics." }),
                );
            };
            if !items.is_empty()
                && let Err(err) = state
                    .store
                    .append_diagnostic(&sandbox.store_id, "diagnostics", &payload.to_string())
                    .await
            {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
            json_response(StatusCode::OK, json!({ "saved": items.len() }))
        }
        "report" => {
            let Some(mut obj) = payload.as_object().cloned() else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid report payload." }),
                );
            };
            obj.insert("threadId".to_owned(), json!(sandbox.thread_id));
            obj.insert("receivedAt".to_owned(), json!(now_ms()));
            if let Err(err) = state
                .store
                .append_diagnostic(
                    &sandbox.store_id,
                    "report",
                    &Value::Object(obj).to_string(),
                )
                .await
            {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
            json_response(StatusCode::OK, json!({ "sent": true }))
        }
        "thread" => {
            let Some(mut obj) = payload.as_object().cloned() else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid thread payload." }),
                );
            };
            let Some(req_session) = obj.get("session").and_then(Value::as_str).map(ToOwned::to_owned) else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid thread payload." }),
                );
            };
            let current_session = sandbox.session_id();
            let next_session = obj
                .get("continue")
                .and_then(Value::as_object)
                .and_then(|step| step.get("session"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);

            if let Some(ref next) = next_session
                && current_session == Some(next.as_str())
            {
                return json_response(StatusCode::OK, json!({ "applied": true }));
            }
            if current_session != Some(req_session.as_str()) {
                return json_response(
                    StatusCode::CONFLICT,
                    json!({ "error": "This session is not the thread's." }),
                );
            }
            if let Some(ref next) = next_session
                && let Err(err) = state
                    .store
                    .update_sandbox_state(
                        &sandbox.thread_id,
                        sandbox.desired_state,
                        SandboxLifecycle::Running(Some(next.clone())),
                    )
                    .await
            {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
            obj.insert("threadId".to_owned(), json!(sandbox.thread_id));
            obj.insert("receivedAt".to_owned(), json!(now_ms()));
            let _ = state
                .store
                .append_diagnostic(
                    &sandbox.store_id,
                    "thread",
                    &Value::Object(obj).to_string(),
                )
                .await;
            json_response(StatusCode::OK, json!({ "applied": true }))
        }
        "relay" => {
            let (status, body) = handle_relay(&state, &verified, &payload).await;
            json_response(status, body)
        }
        "automation" => {
            let (status, body) = handle_automation(&state, &verified, &payload).await;
            json_response(status, body)
        }
        "push" => json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "Push notifications are not supported in self-hosted mode." }),
        ),
        _ => json_response(StatusCode::NOT_FOUND, json!({ "error": "Not found." })),
    }
}
