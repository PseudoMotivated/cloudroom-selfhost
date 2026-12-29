use super::logins::inject_saved_logins;
pub(super) use super::wake::safe_status;
use super::wake::{ensure_sandbox_awake, observe_sandbox, observed_lxc_state, wake_lock_for};
use super::{non_empty_str, unlimited_usage_response};
use crate::AppState;
use crate::stdb_client::{SandboxRecord, ThreadLifecycleState, now_ms, unix_ms_to_iso8601};
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::DesiredSandboxState;
use http::StatusCode;
use ring::digest::{SHA256, digest};
use serde_json::{Map, Value, json};

pub(super) fn make_store_id(thread_id: &str) -> String {
    let hash = hex::encode(digest(&SHA256, thread_id.as_bytes()).as_ref());
    format!("st_{}", &hash[..16])
}

fn is_valid_session_id(candidate: &str) -> bool {
    let Some(rest) = candidate.strip_prefix("cr_") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 80
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn normalize_session_id(candidate: Option<&str>, fallback_store_id: &str) -> String {
    if let Some(s) = candidate
        && is_valid_session_id(s)
    {
        return s.to_owned();
    }
    let cleaned: String = fallback_store_id
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                b as char
            } else {
                '_'
            }
        })
        .take(77)
        .collect();
    format!("cr_{cleaned}")
}

pub(super) fn parse_secrets_field(value: Option<&Value>) -> Option<Vec<String>> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
        ),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Some(Vec::new());
            }
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
                return Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect(),
                );
            }
            Some(
                trimmed
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
            )
        }
        Some(_) => None,
    }
}

fn build_reach(rec: &SandboxRecord) -> Value {
    let restricted_env = rec
        .environment_id
        .as_deref()
        .is_some_and(|s| !s.is_empty());
    let allow_mac = if restricted_env { false } else { rec.allow_mac };
    json!({
        "keys": rec.secrets,
        "environment": rec.environment_id,
        "allow_mac": allow_mac,
        "mac_jobs": allow_mac,
        "unlockable": rec.secrets.is_some() || !rec.allow_mac
    })
}

#[derive(Debug, Clone, Copy)]
pub(super) enum WakeSource {
    Template,
    Spare,
    Resume,
    Reuse,
}

impl WakeSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Template => "template",
            Self::Spare => "spare",
            Self::Resume => "resume",
            Self::Reuse => "reuse",
        }
    }
}

pub(super) enum SandboxViewState<'a> {
    New,
    Awake {
        record: &'a SandboxRecord,
        startup: Option<(WakeSource, u64)>,
    },
    Asleep(Option<&'a SandboxRecord>),
    Failed { generation: u64, issue: &'static str },
    Archived,
    Deleted,
}

pub(super) fn build_view(thread: &str, view: SandboxViewState<'_>) -> Value {
    let (state_str, generation, awake_record, startup, issue) = match view {
        SandboxViewState::New => ("new", 1, None, None, None),
        SandboxViewState::Awake { record, startup } => {
            ("awake", record.generation, Some(record), startup, None)
        }
        SandboxViewState::Asleep(rec) => ("asleep", rec.map(|r| r.generation).unwrap_or(1), None, None, None),
        SandboxViewState::Failed { generation, issue } => ("failed", generation, None, None, Some(issue)),
        SandboxViewState::Archived => ("archived", 1, None, None, None),
        SandboxViewState::Deleted => ("deleted", 1, None, None, None),
    };

    let mut obj = Map::new();
    obj.insert("thread".to_owned(), json!(thread));
    obj.insert("state".to_owned(), json!(state_str));
    obj.insert("generation".to_owned(), json!(generation));
    obj.insert("issue".to_owned(), json!(issue));
    obj.insert("vps".to_owned(), json!(false));
    if let Some(r) = awake_record {
        obj.insert("origin".to_owned(), json!(r.core_url));
        obj.insert("coreUrl".to_owned(), json!(r.core_url));
        obj.insert("token".to_owned(), json!(r.core_token));
        obj.insert("reach".to_owned(), build_reach(r));
    }
    if let Some((source, duration_ms)) = startup {
        obj.insert(
            "startup".to_owned(),
            json!({ "source": source.as_str(), "duration_ms": duration_ms }),
        );
    }
    Value::Object(obj)
}

pub(super) async fn handle_sandboxes(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "wake" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let state = state.clone();
            let body = body.clone();
            tokio::spawn(async move { ensure_sandbox_awake(&state, &thread, &body).await })
                .await.map_err(|e| e.to_string())?
        }
        "awake" => {
            let records = state.store.list_sandboxes().await.map_err(|e| e.to_string())?;
            let mut sandboxes = Vec::new();
            for rec in records {
                if safe_status(state, &rec.sandbox_name).await == SandboxState::Running {
                    sandboxes.push(json!({
                        "thread": rec.thread_id,
                        "origin": rec.core_url,
                        "token": rec.core_token
                    }));
                }
            }
            Ok((
                StatusCode::OK,
                json!({
                    "sandboxes": sandboxes,
                    "runs": [],
                    "recheck_ms": 15_000
                }),
            ))
        }
        "lookup" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "mode" => Ok((
            StatusCode::OK,
            json!({
                "sandboxes": true,
                "limited": false,
                "queue": null,
                "region_blocked": false,
                "capacity": null,
                "plan": "self-hosted",
                "preload": false,
                "failed_renewal": null,
                "recheck_ms": 300_000
            }),
        )),
        "usage" => Ok((StatusCode::OK, unlimited_usage_response())),
        "usage_wave" => Ok((StatusCode::OK, json!({ "wave": null }))),
        "usage_view" => Ok((
            StatusCode::OK,
            json!({
                "plan": "self-hosted",
                "credits": 0,
                "credits_limit": 999_999,
                "threads_left": 999_999,
                "threads_hour_left": 999_999,
                "rows": []
            }),
        )),
        "thread_credits" => Ok((
            StatusCode::OK,
            json!({
                "since": unix_ms_to_iso8601(now_ms()),
                "credits": 0,
                "minutes": [],
                "gpu": []
            }),
        )),
        "capabilities" => Ok((StatusCode::OK, json!({ "capabilities": null }))),
        "warm" => {
            state.refill_spare.notify_one();
            Ok((StatusCode::OK, json!({ "ok": true, "recheck_ms": 300_000 })))
        }
        "secrets" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((
                    StatusCode::OK,
                    json!({
                        "secrets": null,
                        "keys": null,
                        "allow_mac": false,
                        "mac_jobs": false,
                        "found": false,
                        "environment": null,
                        "unlockable": false
                    }),
                ));
            };
            let restricted_env = rec
                .environment_id
                .as_deref()
                .is_some_and(|s| !s.is_empty());
            let allow_mac = if restricted_env { false } else { rec.allow_mac };
            let secrets_val = if restricted_env {
                json!([])
            } else {
                json!(rec.secrets)
            };
            Ok((
                StatusCode::OK,
                json!({
                    "secrets": secrets_val,
                    "keys": rec.secrets,
                    "allow_mac": allow_mac,
                    "mac_jobs": allow_mac,
                    "found": true,
                    "environment": rec.environment_id,
                    "unlockable": rec.secrets.is_some() || !rec.allow_mac
                }),
            ))
        }
        "allow_mac" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox not found." })));
            };
            rec.allow_mac = true;
            rec.updated_at_ms = now_ms();
            state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true, "allow_mac": true })))
        }
        "unlock_access" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox not found." })));
            };
            rec.secrets = None;
            rec.allow_mac = true;
            rec.updated_at_ms = now_ms();
            state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "ok": true, "secrets": null, "allow_mac": true }),
            ))
        }
        "children" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let children: Vec<Value> = state
                .store
                .list_children(&thread)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|rec| {
                    json!({
                        "thread": rec.thread_id,
                        "sandboxName": rec.sandbox_name,
                        "coreUrl": rec.core_url,
                        "origin": rec.core_url,
                        "storeId": rec.store_id,
                        "session": rec.session_id(),
                        "parent": rec.parent_thread_id,
                        "environment": rec.environment_id,
                        "gpuAttached": rec.gpu_attached,
                        "createdAt": rec.created_at_ms,
                        "updatedAt": rec.updated_at_ms
                    })
                })
                .collect();
            Ok((StatusCode::OK, json!({ "children": children })))
        }
        "stop" | "archive" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let (desired, view) = if action == "archive" {
                (DesiredSandboxState::Archived, SandboxViewState::Archived)
            } else {
                (DesiredSandboxState::Stopped, SandboxViewState::Asleep(None))
            };
            if let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                let status = safe_status(state, &rec.sandbox_name).await;
                if status == SandboxState::Running {
                    state
                        .driver
                        .stop(&rec.sandbox_name, false)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let next_lifecycle = rec.lifecycle.clone().after_stop(observed_lxc_state(status));
                state
                    .store
                    .update_sandbox_state(&thread, desired, next_lifecycle)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "restore" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "delete" | "remove" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            if let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                state
                    .driver
                    .delete(&rec.sandbox_name)
                    .await
                    .map_err(|e| e.to_string())?;
                state.store.delete_sandbox(&thread).await.map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, build_view(&thread, SandboxViewState::Deleted)))
        }
        "label" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            if let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                if let Some(s) = non_empty_str(body.get("session")) {
                    rec.lifecycle = rec.lifecycle.with_session(Some(s));
                }
                if body.get("parent") == Some(&Value::Null) {
                    rec.parent_thread_id = None;
                } else if let Some(p) = non_empty_str(body.get("parent")) {
                    rec.parent_thread_id = Some(p);
                }
                rec.updated_at_ms = now_ms();
                state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, json!({ "saved": true })))
        }
        "threads" => {
            let sandboxes = state.store.list_sandboxes().await.map_err(|e| e.to_string())?;
            let thread_rows = state.store.list_threads().await.unwrap_or_default();
            let project_rows = state.store.list_projects().await.unwrap_or_default();
            let mut thread_by_id: std::collections::HashMap<String, crate::stdb_client::ThreadRowRecord> =
                std::collections::HashMap::new();
            for row in thread_rows {
                if let Some(sbx) = row.sandbox_thread_id.clone() {
                    thread_by_id.insert(sbx, row.clone());
                }
                thread_by_id.insert(row.id.clone(), row);
            }
            let mut project_by_id: std::collections::HashMap<String, crate::stdb_client::ProjectRecord> =
                std::collections::HashMap::new();
            for proj in project_rows {
                project_by_id.insert(proj.id.clone(), proj);
            }
            let threads: Vec<Value> = sandboxes
                .into_iter()
                .map(|rec| {
                    let created_iso = unix_ms_to_iso8601(rec.created_at_ms);
                    let updated_iso = unix_ms_to_iso8601(rec.updated_at_ms);
                    let row = thread_by_id.get(&rec.thread_id);
                    let project_id = row
                        .map(|r| r.project_id.clone())
                        .unwrap_or_else(|| "personal".to_owned());
                    let project_rec = project_by_id.get(&project_id);
                    let project_name = project_rec.map(|p| p.name.clone());
                    let repository = project_rec.and_then(|p| p.repo_url.clone());
                    let title = row.and_then(|r| r.title.clone());
                    let thread_state = match row.map(|r| r.status) {
                        Some(ThreadLifecycleState::Archived)
                        | Some(ThreadLifecycleState::Deleted) => "archived",
                        _ => "open",
                    };
                    json!({
                        "thread": rec.thread_id,
                        "session": normalize_session_id(rec.session_id(), &rec.store_id),
                        "project": project_id,
                        "project_name": project_name,
                        "repository": repository,
                        "title": title,
                        "state": thread_state,
                        "sandbox": rec.sandbox_name,
                        "harness": null,
                        "model": null,
                        "reasoning": null,
                        "parent": rec.parent_thread_id,
                        "parent_state": null,
                        "loop": false,
                        "pinned_at": null,
                        "created_at": created_iso,
                        "woke_at": updated_iso,
                        "updated_at": updated_iso
                    })
                })
                .collect();
            Ok((
                StatusCode::OK,
                json!({
                    "threads": threads,
                    "next": "",
                    "more": false,
                    "recheck_ms": 60_000,
                    "recheck_offline_ms": 600_000
                }),
            ))
        }
        "records" => {
            let thread_ref = non_empty_str(body.get("thread"))
                .or_else(|| non_empty_str(body.get("store")));
            let Some(thread_ref) = thread_ref else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let sandbox = match state.store.get_sandbox(&thread_ref).await.map_err(|e| e.to_string())? {
                Some(rec) => Some(rec),
                None => state
                    .store
                    .get_sandbox_by_store(&thread_ref)
                    .await
                    .map_err(|e| e.to_string())?,
            };
            let store_id = match &sandbox {
                Some(rec) => rec.store_id.clone(),
                None => non_empty_str(body.get("store"))
                    .unwrap_or_else(|| make_store_id(&thread_ref)),
            };
            let explicit_session = non_empty_str(body.get("session"));
            let session = explicit_session
                .clone()
                .or_else(|| sandbox.as_ref().and_then(|s| s.session_id().map(ToOwned::to_owned)))
                .unwrap_or_default();
            let after = body
                .get("after")
                .and_then(Value::as_u64)
                .or_else(|| body.get("after").and_then(Value::as_str).and_then(|s| s.parse().ok()))
                .unwrap_or(0);
            let limit = body
                .get("limit")
                .and_then(Value::as_u64)
                .or_else(|| body.get("limit").and_then(Value::as_str).and_then(|s| s.parse().ok()))
                .unwrap_or(1000) as usize;
            let chunks = if !session.is_empty() {
                let found = state
                    .store
                    .list_history_chunks(&store_id, &session)
                    .await
                    .map_err(|e| e.to_string())?;
                if found.is_empty() && explicit_session.is_none() {
                    state
                        .store
                        .list_history_chunks_by_store(&store_id)
                        .await
                        .map_err(|e| e.to_string())?
                } else {
                    found
                }
            } else {
                state
                    .store
                    .list_history_chunks_by_store(&store_id)
                    .await
                    .map_err(|e| e.to_string())?
            };
            match crate::core_api::history::decode_records(chunks, after, limit) {
                Ok((records, more)) => Ok((StatusCode::OK, json!({ "records": records, "more": more }))),
                Err(err) => Ok((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err }))),
            }
        }
        "local" => Ok((StatusCode::OK, json!({ "saved": true }))),
        "move" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "from_copy" | "codex" => Ok((StatusCode::OK, json!({ "ok": true }))),
        "github" => {
            if let Some(thread) = non_empty_str(body.get("thread"))
                && let Ok(Some(rec)) = state.store.get_sandbox(&thread).await
                && safe_status(state, &rec.sandbox_name).await == SandboxState::Running
            {
                inject_saved_logins(state, &rec.sandbox_name).await;
            }
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        _ => {
            let label = if action.is_empty() { "(empty)" } else { action };
            Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("Unknown sandbox action: {label}") }),
            ))
        }
    }
}

pub(crate) async fn wake_sandbox_for_thread(
    state: &AppState,
    thread: &str,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    ensure_sandbox_awake(state, thread, body).await
}

pub(super) async fn handle_vps(_state: &AppState, body: &Map<String, Value>) -> Result<Value, String> {
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");

    if action == "code" {
        return Ok(json!({ "code": "SELFHOST", "expiresAt": null }));
    }

    Ok(json!({
        "connected": false,
        "name": null,
        "useForCloud": false,
        "fallback": false,
        "busy": null,
        "state": "disconnected",
        "critical": null,
        "health": null
    }))
}
