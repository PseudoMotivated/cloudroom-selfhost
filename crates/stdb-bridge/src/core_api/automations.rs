use crate::AppState;
use crate::auth::VerifiedCoreSandbox;
use crate::stdb_client::{LoopRecord, SandboxRecord};
use cloudroom_host_state::now_ms;
use cloudroom_selfhost_protocol::{LoopKind, LoopMode, LoopRunState, compute_next_fire_secs};
use http::StatusCode;
use serde_json::{Map, Value, json};
use uuid::Uuid;

const SCHEDULE_KEYS: &[&str] = &[
    "cron",
    "timezone",
    "at",
    "run_at",
    "delay",
    "interval_secs",
    "if_changed",
    "backoff",
    "max_interval",
];

async fn handle_list(state: &AppState, thread_id: &str) -> (StatusCode, Value) {
    match state.store.list_loops().await {
        Ok(loops) => {
            let automations: Vec<Value> = loops
                .into_iter()
                .filter(|l| l.payload.get("thread_id").and_then(Value::as_str) == Some(thread_id))
                .map(|l| {
                    let kind =
                        LoopKind::from_opt_str(l.payload.get("kind").and_then(Value::as_str));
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
    }
}

async fn handle_create(
    state: &AppState,
    sandbox: &SandboxRecord,
    obj: &Map<String, Value>,
    now: i64,
) -> (StatusCode, Value) {
    let id = Uuid::new_v4().to_string();
    let is_wake = (obj.get("at").and_then(Value::as_str).is_some()
        || obj.get("run_at").and_then(Value::as_str).is_some()
        || obj.get("delay").and_then(Value::as_str).is_some())
        && obj.get("new_thread").and_then(Value::as_bool) != Some(true);
    let mut schedule = Map::new();
    if let Some(nested) = obj.get("schedule").and_then(Value::as_object) {
        for (k, v) in nested {
            schedule.insert(k.clone(), v.clone());
        }
    }
    for key in SCHEDULE_KEYS {
        if let Some(v) = obj.get(*key) {
            schedule.insert((*key).to_owned(), v.clone());
        }
    }
    if let Some(v) = obj.get("webhook") {
        schedule.insert("webhook".to_owned(), v.clone());
    }
    let paused = obj.get("paused").and_then(Value::as_bool).unwrap_or(false)
        || obj.get("enabled").and_then(Value::as_bool) == Some(false);
    let schedule_json = Value::Object(schedule.clone()).to_string();
    let next_fire_secs = match compute_next_fire_secs(&schedule_json, now / 1000) {
        Ok(v) => v,
        Err(err) => return (StatusCode::BAD_REQUEST, json!({ "error": err.to_string() })),
    };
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
        mode: LoopMode::from_parts(paused, next_fire_secs.unwrap_or(0)),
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

async fn handle_existing_action(
    state: &AppState,
    action: &str,
    id: &str,
    existing: LoopRecord,
    obj: &Map<String, Value>,
    now: i64,
) -> (StatusCode, Value) {
    match action {
        "delete" => {
            if LoopKind::from_opt_str(obj.get("kind").and_then(Value::as_str)) == LoopKind::Wake
                && LoopKind::from_opt_str(existing.payload.get("kind").and_then(Value::as_str))
                    != LoopKind::Wake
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
        "pause" | "resume" => {
            let mut next = existing;
            next.mode = LoopMode::from_parts(action == "pause", next.mode.interval_secs());
            next.updated_at_ms = now;
            match state.store.upsert_loop(next).await {
                Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true })),
                Err(err) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                ),
            }
        }
        "run" => match state.store.trigger_loop_now(id).await {
            Ok(()) => (
                StatusCode::OK,
                json!({ "id": id, "ok": true, "queued": true }),
            ),
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            ),
        },
        "runs" => match state.store.list_loop_runs(id).await {
            Ok(items) => {
                let runs: Vec<Value> = items
                    .into_iter()
                    .map(|item| {
                        let detail = match &item.state {
                            LoopRunState::Done(s)
                            | LoopRunState::Skipped(s)
                            | LoopRunState::Failed(s) => s.clone(),
                            LoopRunState::Dispatched(info) => info.request_id.clone(),
                            LoopRunState::Pending => String::new(),
                        };
                        json!({
                            "id": item.id,
                            "loop_id": item.loop_id,
                            "fired_at": item.fired_at_ms,
                            "fired_at_ms": item.fired_at_ms,
                            "state": item.state.label(),
                            "detail": detail
                        })
                    })
                    .collect();
                (StatusCode::OK, json!({ "id": id, "runs": runs }))
            }
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            ),
        },
        "update" => handle_update(state, id, existing, obj, now).await,
        _ => (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown automation action." }),
        ),
    }
}

async fn handle_update(
    state: &AppState,
    id: &str,
    mut next: LoopRecord,
    obj: &Map<String, Value>,
    now: i64,
) -> (StatusCode, Value) {
    if let Some(nested) = obj.get("schedule").and_then(Value::as_object) {
        for (k, v) in nested {
            if v.is_null() {
                next.schedule.remove(k);
            } else {
                next.schedule.insert(k.clone(), v.clone());
            }
        }
    }
    for key in SCHEDULE_KEYS {
        if let Some(v) = obj.get(*key) {
            if v.is_null() {
                next.schedule.remove(*key);
            } else {
                next.schedule.insert((*key).to_owned(), v.clone());
            }
        }
    }
    for (k, v) in obj {
        if k != "thread_id" {
            next.payload.insert(k.clone(), v.clone());
        }
    }
    if let Some(name) = obj.get("name").and_then(Value::as_str) {
        next.name = name.to_owned();
    }
    let next_paused = if let Some(paused) = obj.get("paused").and_then(Value::as_bool) {
        paused
    } else if let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) {
        !enabled
    } else {
        next.mode.is_paused()
    };
    let schedule_json = Value::Object(next.schedule.clone()).to_string();
    let next_fire_secs = match compute_next_fire_secs(&schedule_json, now / 1000) {
        Ok(v) => v,
        Err(err) => return (StatusCode::BAD_REQUEST, json!({ "error": err.to_string() })),
    };
    next.mode = LoopMode::from_parts(next_paused, next_fire_secs.unwrap_or(0));
    next.updated_at_ms = now;
    match state.store.upsert_loop(next).await {
        Ok(_) => (StatusCode::OK, json!({ "id": id, "ok": true })),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": err.to_string() }),
        ),
    }
}

pub(super) async fn handle_automation(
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
        "list" => handle_list(state, &sandbox.thread_id).await,
        "create" => handle_create(state, sandbox, obj, now).await,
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
            let Some(id) = obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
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
            if existing.payload.get("thread_id").and_then(Value::as_str)
                != Some(sandbox.thread_id.as_str())
            {
                return (
                    StatusCode::FORBIDDEN,
                    json!({ "error": "Automation belongs to another thread." }),
                );
            }
            handle_existing_action(state, action, id, existing, obj, now).await
        }
    }
}
