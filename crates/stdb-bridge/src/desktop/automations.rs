use super::settings::{get_settings, patch_settings};
use super::{json_response, non_empty_str};
use crate::stdb_client::{LoopRecord, SpacetimeStore, now_ms, unix_ms_to_iso8601};
use axum::response::Response;
use cloudroom_selfhost_protocol::{
    LoopKind, LoopMode, LoopOrigin, LoopRunState, compute_next_fire_secs,
};
use http::StatusCode;
use serde_json::{Map, Value, json};
use uuid::Uuid;

fn format_loop_for_api(rec: &LoopRecord) -> Value {
    let payload = &rec.payload;
    let schedule = &rec.schedule;
    let origin = LoopOrigin::from_opt_str(payload.get("origin").and_then(Value::as_str));
    let kind = LoopKind::from_opt_str(payload.get("kind").and_then(Value::as_str));
    let secrets = payload.get("secrets").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
    });
    json!({
        "id": rec.id,
        "thread_id": payload.get("thread_id").and_then(Value::as_str).unwrap_or(""),
        "session_id": payload.get("session_id").and_then(Value::as_str),
        "project_id": if rec.project_id.is_empty() { None } else { Some(rec.project_id.as_str()) },
        "name": rec.name,
        "prompt": payload.get("prompt").and_then(Value::as_str).unwrap_or(""),
        "cron": schedule.get("cron").and_then(Value::as_str),
        "timezone": schedule.get("timezone").and_then(Value::as_str).unwrap_or("UTC"),
        "run_at": schedule.get("run_at").and_then(Value::as_str),
        "enabled": !rec.mode.is_paused(),
        "next_run_at": schedule.get("next_run_at").and_then(Value::as_str),
        "last_run_at": rec.last_run_at_ms.map(unix_ms_to_iso8601),
        "last_error": null,
        "failures": 0,
        "runs": payload.get("runs").and_then(Value::as_u64).unwrap_or(0),
        "origin": origin.as_str(),
        "created_at": unix_ms_to_iso8601(rec.created_at_ms),
        "updated_at": unix_ms_to_iso8601(rec.updated_at_ms),
        "kind": kind.as_str(),
        "new_thread": payload.get("new_thread").and_then(Value::as_bool).unwrap_or(false),
        "script": payload.get("script").and_then(Value::as_str),
        "secrets": secrets,
        "allow_mac": payload.get("allow_mac").and_then(Value::as_bool),
        "priority": payload.get("priority").and_then(Value::as_i64).unwrap_or(2),
        "pin_model": payload.get("pin_model").and_then(Value::as_bool).unwrap_or(false),
        "schedule": rec.schedule,
        "payload": rec.payload
    })
}

pub(super) async fn handle_automations(
    store: &SpacetimeStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("list");
    match action {
        "list" => {
            let thread_filter = body.get("thread").and_then(Value::as_str);
            let project_filter = body.get("project").and_then(Value::as_str);
            let loops: Vec<Value> = store
                .list_loops()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|l| {
                    if let Some(tf) = thread_filter
                        && l.payload.get("thread_id").and_then(Value::as_str) != Some(tf)
                    {
                        return false;
                    }
                    if let Some(pf) = project_filter
                        && l.project_id != pf
                    {
                        return false;
                    }
                    true
                })
                .map(|l| format_loop_for_api(&l))
                .collect();
            Ok((StatusCode::OK, json!({ "automations": loops })))
        }
        "create" => {
            let now = now_ms();
            let id = non_empty_str(body.get("id"))
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let mut schedule = body
                .get("schedule")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for key in [
                "cron",
                "timezone",
                "run_at",
                "next_run_at",
                "at",
                "delay",
                "interval_secs",
            ] {
                if let Some(v) = body.get(key) {
                    schedule.insert(key.to_owned(), v.clone());
                }
            }
            let mut payload = body
                .get("payload")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let thread_id = body
                .get("thread")
                .or_else(|| body.get("thread_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let session_id = body
                .get("session")
                .or_else(|| body.get("session_id"))
                .and_then(Value::as_str);
            payload.insert("thread_id".to_owned(), json!(thread_id));
            payload.insert("session_id".to_owned(), json!(session_id));
            payload.insert(
                "prompt".to_owned(),
                json!(body.get("prompt").and_then(Value::as_str).unwrap_or("")),
            );
            payload.insert(
                "new_thread".to_owned(),
                json!(body.get("new_thread").and_then(Value::as_bool).unwrap_or(false)),
            );
            payload.insert(
                "script".to_owned(),
                json!(body.get("script").and_then(Value::as_str)),
            );
            payload.insert(
                "secrets".to_owned(),
                body.get("secrets")
                    .filter(|v| v.is_array())
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            payload.insert(
                "allow_mac".to_owned(),
                json!(body.get("allow_mac").and_then(Value::as_bool)),
            );
            payload.insert(
                "origin".to_owned(),
                json!(LoopOrigin::from_opt_str(body.get("origin").and_then(Value::as_str)).as_str()),
            );
            payload.insert(
                "kind".to_owned(),
                json!(LoopKind::from_opt_str(body.get("kind").and_then(Value::as_str)).as_str()),
            );
            payload.insert(
                "priority".to_owned(),
                json!(body.get("priority").and_then(Value::as_i64).unwrap_or(2)),
            );
            payload.insert(
                "pin_model".to_owned(),
                json!(body.get("pin_model").and_then(Value::as_bool).unwrap_or(false)),
            );
            payload.insert("runs".to_owned(), json!(0));

            let project_id = body
                .get("project")
                .or_else(|| body.get("project_id"))
                .and_then(Value::as_str)
                .unwrap_or("personal")
                .to_owned();
            let name = non_empty_str(body.get("name")).unwrap_or_else(|| "Loop".to_owned());
            let paused = body.get("enabled").and_then(Value::as_bool) == Some(false)
                || body.get("paused").and_then(Value::as_bool) == Some(true);
            let schedule_json = Value::Object(schedule.clone()).to_string();
            let next_fire_secs = match compute_next_fire_secs(&schedule_json, now / 1000) {
                Ok(v) => v,
                Err(err) => {
                    return Ok((
                        StatusCode::BAD_REQUEST,
                        json!({ "error": err.to_string() }),
                    ));
                }
            };
            let mode = LoopMode::from_parts(paused, next_fire_secs.unwrap_or(0));

            let rec = store
                .upsert_loop(LoopRecord {
                    id,
                    project_id,
                    name,
                    schedule,
                    payload,
                    mode,
                    created_at_ms: now,
                    updated_at_ms: now,
                    last_run_at_ms: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "automation": format_loop_for_api(&rec) })))
        }
        "update" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let Some(mut existing) = store.get_loop(&id).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Loop not found." })));
            };
            if let Some(sched) = body.get("schedule").and_then(Value::as_object) {
                for (k, v) in sched {
                    if v.is_null() {
                        existing.schedule.remove(k);
                    } else {
                        existing.schedule.insert(k.clone(), v.clone());
                    }
                }
            }
            for key in [
                "cron",
                "timezone",
                "run_at",
                "next_run_at",
                "at",
                "delay",
                "interval_secs",
            ] {
                if let Some(v) = body.get(key) {
                    if v.is_null() {
                        existing.schedule.remove(key);
                    } else {
                        existing.schedule.insert(key.to_owned(), v.clone());
                    }
                }
            }
            if let Some(pl) = body.get("payload").and_then(Value::as_object) {
                for (k, v) in pl {
                    existing.payload.insert(k.clone(), v.clone());
                }
            }
            for key in ["prompt", "script", "allow_mac", "priority", "pin_model", "computer"] {
                if let Some(v) = body.get(key) {
                    existing.payload.insert(key.to_owned(), v.clone());
                }
            }
            let next_paused = if let Some(enabled) = body.get("enabled").and_then(Value::as_bool) {
                !enabled
            } else if let Some(paused) = body.get("paused").and_then(Value::as_bool) {
                paused
            } else {
                existing.mode.is_paused()
            };
            let schedule_json = Value::Object(existing.schedule.clone()).to_string();
            let next_fire_secs = match compute_next_fire_secs(&schedule_json, now_ms() / 1000) {
                Ok(v) => v,
                Err(err) => {
                    return Ok((
                        StatusCode::BAD_REQUEST,
                        json!({ "error": err.to_string() }),
                    ));
                }
            };
            existing.mode = LoopMode::from_parts(next_paused, next_fire_secs.unwrap_or(0));
            if let Some(name) = non_empty_str(body.get("name")) {
                existing.name = name;
            }
            if let Some(project) = body.get("project").and_then(Value::as_str) {
                existing.project_id = project.to_owned();
            }
            existing.updated_at_ms = now_ms();
            let updated = store.upsert_loop(existing).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "automation": format_loop_for_api(&updated) }),
            ))
        }
        "delete" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let deleted = store.delete_loop(&id).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true, "deleted": deleted })))
        }
        "run" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let Some(existing) = store.get_loop(&id).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Loop not found." })));
            };
            store
                .trigger_loop_now(&id)
                .await
                .map_err(|e| e.to_string())?;
            let updated = store
                .get_loop(&id)
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or(existing);
            Ok((
                StatusCode::OK,
                json!({ "ok": true, "queued": true, "automation": format_loop_for_api(&updated) }),
            ))
        }
        "runs" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            if store.get_loop(&id).await.map_err(|e| e.to_string())?.is_none() {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Loop not found." })));
            }
            let items = store.list_loop_runs(&id).await.map_err(|e| e.to_string())?;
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
            Ok((StatusCode::OK, json!({ "id": id, "runs": runs })))
        }
        "archived" => {
            let thread = body.get("thread").and_then(Value::as_str).unwrap_or("");
            if !thread.is_empty() {
                let now = now_ms();
                for mut rec in store.list_loops().await.map_err(|e| e.to_string())? {
                    if rec.payload.get("thread_id").and_then(Value::as_str) == Some(thread)
                        && let LoopMode::Active(secs) = rec.mode
                    {
                        rec.mode = LoopMode::Paused(secs);
                        rec.updated_at_ms = now;
                        store.upsert_loop(rec).await.map_err(|e| e.to_string())?;
                    }
                }
            }
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        "settings" => {
            let settings = get_settings(store).await.map_err(|e| e.to_string())?;
            let mut current = settings
                .get("automationSettings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut changed = false;
            for (k, v) in body {
                if k != "action" {
                    current.insert(k.clone(), v.clone());
                    changed = true;
                }
            }
            if changed {
                let mut patch = Map::new();
                patch.insert("automationSettings".to_owned(), Value::Object(current.clone()));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, Value::Object(current)))
        }
        "tokens" => Ok((StatusCode::OK, json!({ "runs": [] }))),
        "history" => Ok((StatusCode::OK, json!({ "history": [] }))),
        "events" => Ok((StatusCode::OK, json!({ "events": [] }))),
        "reports" => Ok((StatusCode::OK, json!({ "reports": [] }))),
        "averages" => Ok((StatusCode::OK, json!({ "averages": [] }))),
        "loop_keys" => Ok((StatusCode::OK, json!({ "keys": [] }))),
        "experimental_agents" => Ok((StatusCode::OK, json!({ "agents": [] }))),
        "ack" | "hook" | "unhook" | "env" | "report" => {
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        _ => Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Unknown automations action: {action}") }),
        )),
    }
}

pub async fn loop_templates() -> Response {
    json_response(StatusCode::OK, json!([]))
}
