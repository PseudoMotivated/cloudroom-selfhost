use super::non_empty_str;
use crate::AppState;
use crate::activation::{
    CORE_UNREACHABLE, LXD_UNREACHABLE, Request, UNASSIGNED_SANDBOX, WakeSource, activate,
    core_is_ready, make_store_id, observed_lxc_state, reconcile_running, wake_lock_for,
};
use crate::history_codec::decode_records;
use crate::http_util::{sandbox_name_for_thread, unlimited_usage_response};
use crate::stdb_client::{ProjectRecord, SandboxRecord, ThreadLifecycleState, ThreadRowRecord};
use cloudroom_host_state::now_ms;
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::credentials::Grant;
use cloudroom_selfhost_protocol::time::unix_ms_to_iso8601;
use cloudroom_selfhost_protocol::{
    DesiredSandboxState, SandboxLifecycle, is_valid_thread_id, sanitize_segment,
};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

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

fn require_thread(body: &Map<String, Value>) -> Result<String, (StatusCode, Value)> {
    let Some(raw) = body.get("thread").and_then(Value::as_str) else {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing thread id." }),
        ));
    };
    if raw.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing thread id." }),
        ));
    }
    if !is_valid_thread_id(raw) {
        return Err((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid thread id." }),
        ));
    }
    Ok(raw.to_owned())
}

fn build_reach(rec: &SandboxRecord) -> Value {
    let access = &rec.access;
    json!({
        "keys": access.keys(),
        "environment": access.environment(),
        "allow_mac": access.mac(),
        "mac_jobs": access.mac(),
        "unlockable": access.environment().is_none() && (!access.providers() || !access.mac())
    })
}

enum SandboxViewState<'a> {
    New,
    Awake {
        record: &'a SandboxRecord,
        startup: Option<(WakeSource, u64)>,
    },
    Asleep(Option<&'a SandboxRecord>),
    Failed {
        generation: u64,
        issue: &'static str,
    },
    Archived,
    Deleted,
}

fn build_view(thread: &str, view: SandboxViewState<'_>) -> Value {
    let (state_str, generation, awake_record, startup, issue) = match view {
        SandboxViewState::New => ("new", 1, None, None, None),
        SandboxViewState::Awake { record, startup } => {
            ("awake", record.generation, Some(record), startup, None)
        }
        SandboxViewState::Asleep(rec) => {
            ("asleep", rec.map(|r| r.generation).unwrap_or(1), None, None, None)
        }
        SandboxViewState::Failed { generation, issue } => {
            ("failed", generation, None, None, Some(issue))
        }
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

async fn observe_sandbox<'a>(
    state: &AppState,
    thread: &str,
    record: Option<&'a SandboxRecord>,
) -> SandboxViewState<'a> {
    let name = record
        .map(|r| r.sandbox_name.clone())
        .unwrap_or_else(|| sandbox_name_for_thread(thread));
    let generation = record.map_or(1, |r| r.generation);
    match (state.driver.status(&name).await, record) {
        (Ok(SandboxState::Running), Some(rec))
            if matches!(rec.lifecycle, SandboxLifecycle::Running(_))
                && core_is_ready(state, rec).await =>
        {
            SandboxViewState::Awake {
                record: rec,
                startup: None,
            }
        }
        (Ok(SandboxState::Running), Some(_)) => SandboxViewState::Failed {
            generation,
            issue: CORE_UNREACHABLE,
        },
        (Ok(SandboxState::Stopped), Some(rec)) => SandboxViewState::Asleep(Some(rec)),
        (Ok(SandboxState::Missing), _) => SandboxViewState::New,
        (Ok(_), None) => SandboxViewState::Failed {
            generation,
            issue: UNASSIGNED_SANDBOX,
        },
        (Err(_), _) => SandboxViewState::Failed {
            generation,
            issue: LXD_UNREACHABLE,
        },
    }
}

async fn handle_awake(state: &AppState) -> Result<(StatusCode, Value), String> {
    let records = state
        .store
        .list_sandboxes()
        .await
        .map_err(|e| e.to_string())?;
    let mut sandboxes = Vec::new();
    for rec in records {
        if matches!(rec.lifecycle, SandboxLifecycle::Running(_))
            && state
                .driver
                .status(&rec.sandbox_name)
                .await
                .map_err(|e| e.to_string())?
                == SandboxState::Running
        {
            sandboxes.push(json!({
                "thread": rec.thread_id,
                "origin": rec.core_url,
                "token": rec.core_token
            }));
        }
    }
    Ok((
        StatusCode::OK,
        json!({ "sandboxes": sandboxes, "runs": [], "recheck_ms": 15_000 }),
    ))
}

async fn handle_observe(state: &AppState, thread: &str) -> Result<(StatusCode, Value), String> {
    let lock = wake_lock_for(state, thread).await;
    let _guard = lock.lock().await;
    let rec = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?;
    let view = observe_sandbox(state, thread, rec.as_ref()).await;
    Ok((StatusCode::OK, build_view(thread, view)))
}

async fn handle_secrets(state: &AppState, thread: &str) -> Result<(StatusCode, Value), String> {
    let Some(rec) = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?
    else {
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
    let mut answer = build_reach(&rec);
    answer["secrets"] = json!(rec.access.keys());
    answer["found"] = json!(true);
    Ok((StatusCode::OK, answer))
}

async fn handle_grant(
    state: &AppState,
    thread: &str,
    grant: Grant,
) -> Result<(StatusCode, Value), String> {
    let lock = wake_lock_for(state, thread).await;
    let _guard = lock.lock().await;
    let Some(mut rec) = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok((
            StatusCode::NOT_FOUND,
            json!({ "error": "Sandbox not found." }),
        ));
    };
    rec.access = match rec.access.grant(grant) {
        Ok(access) => access,
        Err(error) => return Ok((StatusCode::BAD_REQUEST, json!({ "error": error }))),
    };
    rec.updated_at_ms = now_ms();
    let rec = state
        .store
        .upsert_sandbox(rec)
        .await
        .map_err(|e| e.to_string())?;
    reconcile_running(state, &rec).await?;
    Ok((
        StatusCode::OK,
        json!({ "ok": true, "secrets": rec.access.keys(), "allow_mac": rec.access.mac() }),
    ))
}

async fn handle_children(state: &AppState, thread: &str) -> Result<(StatusCode, Value), String> {
    let children: Vec<Value> = state
        .store
        .list_children(thread)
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
                "environment": rec.access.environment(),
                "gpuAttached": rec.gpu_attached,
                "createdAt": rec.created_at_ms,
                "updatedAt": rec.updated_at_ms
            })
        })
        .collect();
    Ok((StatusCode::OK, json!({ "children": children })))
}

async fn handle_stop(
    state: &AppState,
    thread: &str,
    archive: bool,
) -> Result<(StatusCode, Value), String> {
    let (desired, view) = if archive {
        (DesiredSandboxState::Archived, SandboxViewState::Archived)
    } else {
        (DesiredSandboxState::Stopped, SandboxViewState::Asleep(None))
    };
    if let Some(rec) = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?
    {
        let status = state
            .driver
            .status(&rec.sandbox_name)
            .await
            .map_err(|e| e.to_string())?;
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
            .update_sandbox_state(thread, desired, next_lifecycle)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok((StatusCode::OK, build_view(thread, view)))
}

async fn handle_delete(state: &AppState, thread: &str) -> Result<(StatusCode, Value), String> {
    let lock = wake_lock_for(state, thread).await;
    let _guard = lock.lock().await;
    if let Some(rec) = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?
    {
        state
            .driver
            .delete(&rec.sandbox_name)
            .await
            .map_err(|e| e.to_string())?;
        state
            .store
            .delete_sandbox(thread)
            .await
            .map_err(|e| e.to_string())?;
    }
    state
        .store
        .set_config(&format!("thread-policy.v1.{thread}"), "null")
        .await
        .map_err(|e| e.to_string())?;
    Ok((
        StatusCode::OK,
        build_view(thread, SandboxViewState::Deleted),
    ))
}

async fn handle_label(
    state: &AppState,
    thread: &str,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    if let Some(mut rec) = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?
    {
        if let Some(s) = non_empty_str(body.get("session")) {
            rec.lifecycle = rec.lifecycle.with_session(Some(s));
        }
        if body.get("parent") == Some(&Value::Null) {
            rec.parent_thread_id = None;
        } else if let Some(p) = non_empty_str(body.get("parent")) {
            rec.parent_thread_id = Some(p);
        }
        rec.updated_at_ms = now_ms();
        state
            .store
            .upsert_sandbox(rec)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok((StatusCode::OK, json!({ "saved": true })))
}

async fn handle_threads(state: &AppState) -> Result<(StatusCode, Value), String> {
    let sandboxes = state
        .store
        .list_sandboxes()
        .await
        .map_err(|e| e.to_string())?;
    let thread_rows = state.store.list_threads().await.unwrap_or_default();
    let project_rows = state.store.list_projects().await.unwrap_or_default();
    let mut thread_by_id: HashMap<String, ThreadRowRecord> = HashMap::new();
    for row in thread_rows {
        if let Some(sbx) = row.sandbox_thread_id.clone() {
            thread_by_id.insert(sbx, row.clone());
        }
        thread_by_id.insert(row.id.clone(), row);
    }
    let project_by_id: HashMap<String, ProjectRecord> = project_rows
        .into_iter()
        .map(|proj| (proj.id.clone(), proj))
        .collect();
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
            let thread_state = match row.map(|r| r.status) {
                Some(ThreadLifecycleState::Archived) | Some(ThreadLifecycleState::Deleted) => {
                    "archived"
                }
                _ => "open",
            };
            json!({
                "thread": rec.thread_id,
                "session": normalize_session_id(rec.session_id(), &rec.store_id),
                "project": project_id,
                "project_name": project_rec.map(|p| p.name.clone()),
                "repository": project_rec.and_then(|p| p.repo_url.clone()),
                "title": row.and_then(|r| r.title.clone()),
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

async fn handle_records(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let Some(thread_ref) =
        non_empty_str(body.get("thread")).or_else(|| non_empty_str(body.get("store")))
    else {
        return Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing thread id." }),
        ));
    };
    if !is_valid_thread_id(&thread_ref) {
        return Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid thread id." }),
        ));
    }
    let sandbox = match state
        .store
        .get_sandbox(&thread_ref)
        .await
        .map_err(|e| e.to_string())?
    {
        Some(rec) => Some(rec),
        None => state
            .store
            .get_sandbox_by_store(&thread_ref)
            .await
            .map_err(|e| e.to_string())?,
    };
    let explicit_store = non_empty_str(body.get("store"));
    if let Some(ref s) = explicit_store
        && sanitize_segment(s).is_none()
    {
        return Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid store id." }),
        ));
    }
    let store_id = match &sandbox {
        Some(rec) => rec.store_id.clone(),
        None => explicit_store.unwrap_or_else(|| make_store_id(&thread_ref)),
    };
    let explicit_session = non_empty_str(body.get("session"));
    let session = explicit_session
        .clone()
        .or_else(|| {
            sandbox
                .as_ref()
                .and_then(|s| s.session_id().map(ToOwned::to_owned))
        })
        .unwrap_or_default();
    let after = body
        .get("after")
        .and_then(Value::as_u64)
        .or_else(|| {
            body.get("after")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok())
        })
        .unwrap_or(0);
    let limit = body
        .get("limit")
        .and_then(Value::as_u64)
        .or_else(|| {
            body.get("limit")
                .and_then(Value::as_str)
                .and_then(|s| s.parse().ok())
        })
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
    match decode_records(chunks, after, limit) {
        Ok((records, more)) => Ok((
            StatusCode::OK,
            json!({ "records": records, "more": more }),
        )),
        Err(err) => Ok((StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err }))),
    }
}

async fn handle_provider_refresh(
    state: &AppState,
    thread: &str,
) -> Result<(StatusCode, Value), String> {
    let lock = wake_lock_for(state, thread).await;
    let _guard = lock.lock().await;
    let Some(rec) = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok((
            StatusCode::NOT_FOUND,
            json!({ "error": "Sandbox not found." }),
        ));
    };
    reconcile_running(state, &rec).await?;
    Ok((StatusCode::OK, json!({ "ok": true })))
}

pub(super) async fn handle_sandboxes(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "wake" => {
            let thread = match require_thread(body) {
                Ok(t) => t,
                Err(resp) => return Ok(resp),
            };
            let activation = match Request::desktop(body) {
                Ok(req) => req,
                Err(error) => return Ok((StatusCode::BAD_REQUEST, json!({ "error": error }))),
            };
            let state = state.clone();
            tokio::spawn(async move {
                let ready = activate(&state, &thread, activation).await?;
                Ok((
                    StatusCode::OK,
                    build_view(
                        &thread,
                        SandboxViewState::Awake {
                            record: &ready.record,
                            startup: Some((ready.source, ready.duration_ms)),
                        },
                    ),
                ))
            })
            .await
            .map_err(|e| e.to_string())?
        }
        "awake" => handle_awake(state).await,
        "lookup" | "restore" | "move" => match require_thread(body) {
            Ok(thread) => handle_observe(state, &thread).await,
            Err(resp) => Ok(resp),
        },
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
        "secrets" => match require_thread(body) {
            Ok(thread) => handle_secrets(state, &thread).await,
            Err(resp) => Ok(resp),
        },
        "allow_mac" => match require_thread(body) {
            Ok(thread) => handle_grant(state, &thread, Grant::Mac).await,
            Err(resp) => Ok(resp),
        },
        "unlock_access" => match require_thread(body) {
            Ok(thread) => handle_grant(state, &thread, Grant::Unlock).await,
            Err(resp) => Ok(resp),
        },
        "children" => match require_thread(body) {
            Ok(thread) => handle_children(state, &thread).await,
            Err(resp) => Ok(resp),
        },
        "stop" => match require_thread(body) {
            Ok(thread) => handle_stop(state, &thread, false).await,
            Err(resp) => Ok(resp),
        },
        "archive" => match require_thread(body) {
            Ok(thread) => handle_stop(state, &thread, true).await,
            Err(resp) => Ok(resp),
        },
        "delete" | "remove" => match require_thread(body) {
            Ok(thread) => handle_delete(state, &thread).await,
            Err(resp) => Ok(resp),
        },
        "label" => match require_thread(body) {
            Ok(thread) => handle_label(state, &thread, body).await,
            Err(resp) => Ok(resp),
        },
        "threads" => handle_threads(state).await,
        "records" => handle_records(state, body).await,
        "local" => Ok((StatusCode::OK, json!({ "saved": true }))),
        "from_copy" => Ok((StatusCode::OK, json!({ "ok": true }))),
        "github" | "codex" | "hermes" | "opencode" => match require_thread(body) {
            Ok(thread) => handle_provider_refresh(state, &thread).await,
            Err(resp) => Ok(resp),
        },
        _ => {
            let label = if action.is_empty() { "(empty)" } else { action };
            Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("Unknown sandbox action: {label}") }),
            ))
        }
    }
}

pub(super) async fn handle_vps(
    _state: &AppState,
    body: &Map<String, Value>,
) -> Result<Value, String> {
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
