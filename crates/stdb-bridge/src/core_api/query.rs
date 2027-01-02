use super::{json_response, sanitize_segment};
use crate::AppState;
use crate::history_codec::decode_records;
use crate::http_util::unlimited_usage_response;
use crate::stdb_client::{SandboxRecord, ThreadLifecycleState};
use axum::response::Response;
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::time::unix_ms_to_iso8601;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};

pub(crate) fn flag_on(query: &BTreeMap<String, String>, key: &str) -> bool {
    matches!(
        query.get(key).map(String::as_str),
        Some("1") | Some("true") | Some("yes")
    )
}

pub(crate) async fn load_catalog(state: &AppState) -> Map<String, Value> {
    let raw = match state.store.get_config("project_catalog").await {
        Ok(Some(raw)) => raw,
        _ => return Map::new(),
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(super) async fn handle_projects(
    state: &AppState,
    query: &BTreeMap<String, String>,
) -> Response {
    let include_personal = flag_on(query, "include_personal");
    let catalog = load_catalog(state).await;
    let projects = match state.store.list_projects().await {
        Ok(items) => items,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };
    let mut out: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for project in &projects {
        seen.push(project.id.clone());
        if project.id == "personal" && !include_personal {
            continue;
        }
        let entry = catalog.get(&project.id);
        let pick = |key: &str| -> Value {
            entry.and_then(|e| e.get(key)).cloned().unwrap_or(Value::Null)
        };
        let repository = project
            .repo_url
            .clone()
            .map(Value::String)
            .unwrap_or_else(|| pick("repository"));
        out.push(json!({
            "id": project.id,
            "name": project.name,
            "repository": repository,
            "default_harness": pick("default_harness"),
            "default_model": pick("default_model"),
            "default_reasoning": pick("default_reasoning")
        }));
    }
    for (id, entry) in &catalog {
        if seen.contains(id) {
            continue;
        }
        if id == "personal" && !include_personal {
            continue;
        }
        out.push(json!({
            "id": id,
            "name": entry.get("name").cloned().unwrap_or(Value::Null),
            "repository": entry.get("repository").cloned().unwrap_or(Value::Null),
            "default_harness": entry.get("default_harness").cloned().unwrap_or(Value::Null),
            "default_model": entry.get("default_model").cloned().unwrap_or(Value::Null),
            "default_reasoning": entry.get("default_reasoning").cloned().unwrap_or(Value::Null)
        }));
    }
    if include_personal && !seen.iter().any(|id| id == "personal") && !catalog.contains_key("personal") {
        out.insert(
            0,
            json!({
                "id": "personal",
                "name": "Personal",
                "repository": null,
                "default_harness": null,
                "default_model": null,
                "default_reasoning": null
            }),
        );
    }
    json_response(StatusCode::OK, json!({ "projects": out }))
}

fn thread_state_label(status: Option<ThreadLifecycleState>) -> &'static str {
    match status {
        Some(ThreadLifecycleState::Archived) | Some(ThreadLifecycleState::Deleted) => "archived",
        _ => "open",
    }
}

pub(super) async fn handle_threads(
    state: &AppState,
    query: &BTreeMap<String, String>,
) -> Response {
    let include_archived = flag_on(query, "archived") || flag_on(query, "include_archived");
    let search = query
        .get("search")
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();
    let rows = match state.store.list_threads().await {
        Ok(items) => items,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };
    let projects = state.store.list_projects().await.unwrap_or_default();
    let mut project_name: HashMap<String, String> = HashMap::new();
    for project in &projects {
        project_name.insert(project.id.clone(), project.name.clone());
    }
    let sandboxes = state.store.list_sandboxes().await.unwrap_or_default();
    let mut sandbox_threads: Vec<String> = sandboxes.iter().map(|s| s.thread_id.clone()).collect();
    sandbox_threads.sort();
    let mut out: Vec<Value> = Vec::new();
    let mut emitted: Vec<String> = Vec::new();
    for row in &rows {
        let state_label = thread_state_label(Some(row.status));
        if state_label == "archived" && !include_archived {
            continue;
        }
        let name = project_name.get(&row.project_id).cloned();
        if !search.is_empty() {
            let hay = [
                row.title.clone().unwrap_or_default(),
                row.id.clone(),
                row.project_id.clone(),
                name.clone().unwrap_or_default(),
            ];
            let matched = hay.iter().any(|h| h.to_lowercase().contains(&search));
            if !matched {
                continue;
            }
        }
        emitted.push(row.id.clone());
        out.push(json!({
            "id": row.id,
            "title": row.title,
            "project": row.project_id,
            "project_name": name,
            "state": state_label,
            "parent": row.parent_thread_id,
            "updated_at": unix_ms_to_iso8601(row.updated_at_ms)
        }));
    }
    for sandbox in &sandboxes {
        if emitted.contains(&sandbox.thread_id) {
            continue;
        }
        if !search.is_empty() {
            let hay = [
                sandbox.thread_id.clone(),
                sandbox.parent_thread_id.clone().unwrap_or_default(),
            ];
            if !hay.iter().any(|h| h.to_lowercase().contains(&search)) {
                continue;
            }
        }
        emitted.push(sandbox.thread_id.clone());
        out.push(json!({
            "id": sandbox.thread_id,
            "title": null,
            "project": "personal",
            "project_name": null,
            "state": "open",
            "parent": sandbox.parent_thread_id,
            "updated_at": unix_ms_to_iso8601(sandbox.updated_at_ms)
        }));
    }
    json_response(StatusCode::OK, json!({ "threads": out, "more": false }))
}

pub(super) async fn handle_usage() -> Response {
    json_response(StatusCode::OK, unlimited_usage_response())
}

fn parse_u64(query: &BTreeMap<String, String>, key: &str, fallback: u64) -> u64 {
    query
        .get(key)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(fallback)
}

fn extract_reply(records: &[Value]) -> Option<String> {
    for record in records.iter().rev() {
        for key in ["reply", "text", "content"] {
            if let Some(text) = record.get(key).and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                return Some(text.to_owned());
            }
        }
        if let Some(message) = record.get("message")
            && let Some(text) = message.get("content").and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return Some(text.to_owned());
        }
        if let Some(payload) = record.get("payload")
            && let Some(text) = payload.get("text").and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return Some(text.to_owned());
        }
    }
    None
}

pub(super) async fn handle_chat(
    state: &AppState,
    caller: &SandboxRecord,
    query: &BTreeMap<String, String>,
) -> Response {
    let target = query
        .get("thread")
        .filter(|s| !s.is_empty())
        .or_else(|| query.get("id").filter(|s| !s.is_empty()))
        .cloned()
        .unwrap_or_else(|| caller.thread_id.clone());
    let sandbox = match state.store.get_sandbox(&target).await {
        Ok(found) => found,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };
    let rows = state.store.list_threads().await.unwrap_or_default();
    let thread_row = rows.iter().find(|r| {
        r.id == target || r.sandbox_thread_id.as_deref() == Some(target.as_str())
    });
    if sandbox.is_none() && thread_row.is_none() {
        return json_response(StatusCode::NOT_FOUND, json!({ "error": "Unknown thread." }));
    }
    let allowed = target == caller.thread_id
        || sandbox
            .as_ref()
            .is_some_and(|s| s.parent_thread_id.as_deref() == Some(caller.thread_id.as_str()))
        || thread_row
            .is_some_and(|r| r.parent_thread_id.as_deref() == Some(caller.thread_id.as_str()));
    if !allowed {
        return json_response(StatusCode::FORBIDDEN, json!({ "error": "Forbidden." }));
    }
    let after = parse_u64(query, "after", 0);
    let full = flag_on(query, "full") || flag_on(query, "all");
    let limit = if full {
        10_000usize
    } else {
        parse_u64(query, "limit", 1000) as usize
    };
    let limit = limit.clamp(1, 10_000);
    let mut records: Vec<Value> = Vec::new();
    let mut more = false;
    if let Some(rec) = &sandbox {
        let explicit_session = query
            .get("session")
            .map(String::as_str)
            .and_then(sanitize_segment);
        let chunks = if let Some(safe_session) = explicit_session {
            state
                .store
                .list_history_chunks(&rec.store_id, safe_session)
                .await
        } else if let Some(safe_session) = rec.session_id().and_then(sanitize_segment) {
            match state
                .store
                .list_history_chunks(&rec.store_id, safe_session)
                .await
            {
                Ok(found) if !found.is_empty() => Ok(found),
                Ok(_) => state.store.list_history_chunks_by_store(&rec.store_id).await,
                Err(err) => Err(err),
            }
        } else {
            state.store.list_history_chunks_by_store(&rec.store_id).await
        };
        match chunks {
            Ok(chunks) => match decode_records(chunks, after, limit) {
                Ok((decoded, has_more)) => {
                    records = decoded;
                    more = has_more;
                }
                Err(err) => {
                    return json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": err }),
                    );
                }
            },
            Err(err) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
        }
    }
    if records.is_empty()
        && let Ok(events) = state.store.list_thread_events(&target).await
    {
            let mut mapped: Vec<Value> = events
                .into_iter()
                .filter(|e| e.sequence > after)
                .map(|e| {
                    let parsed = serde_json::from_str::<Value>(&e.payload_json).unwrap_or_else(
                        |_| json!({ "kind": e.kind, "payload": e.payload_json }),
                    );
                    let mut obj = match parsed {
                        Value::Object(map) => map,
                        other => {
                            let mut map = Map::new();
                            map.insert("kind".to_owned(), json!(e.kind));
                            map.insert("payload".to_owned(), other);
                            map
                        }
                    };
                    obj.entry("sequence".to_owned())
                        .or_insert_with(|| json!(e.sequence));
                    obj.entry("kind".to_owned())
                        .or_insert_with(|| json!(e.kind));
                    Value::Object(obj)
                })
                .collect();
        more = mapped.len() > limit;
        mapped.truncate(limit);
        records = mapped;
    }
    if let Some(at) = query.get("input").filter(|s| !s.is_empty()) {
        let offset = parse_u64(query, "offset", 0) as usize;
        let needle = at.as_str();
        for record in &records {
            let text = record
                .get("input")
                .and_then(Value::as_str)
                .or_else(|| record.get("text").and_then(Value::as_str))
                .unwrap_or("");
            if text.contains(needle) || record.to_string().contains(needle) {
                let rest: String = text.chars().skip(offset).collect();
                return json_response(
                    StatusCode::OK,
                    json!({ "id": target, "input": rest, "offset": offset }),
                );
            }
        }
        return json_response(StatusCode::NOT_FOUND, json!({ "error": "Unknown input." }));
    }
    let driver_state = match &sandbox {
        Some(rec) => state
            .driver
            .status(&rec.sandbox_name)
            .await
            .unwrap_or(SandboxState::Missing),
        None => SandboxState::Missing,
    };
    let state_label = if matches!(
        thread_row.map(|r| r.status),
        Some(ThreadLifecycleState::Archived) | Some(ThreadLifecycleState::Deleted)
    ) {
        "archived"
    } else {
        match driver_state {
            SandboxState::Running => "running",
            SandboxState::Stopped => "asleep",
            SandboxState::Missing => {
                if sandbox.is_some() {
                    "asleep"
                } else {
                    "open"
                }
            }
        }
    };
    let mut body = Map::new();
    body.insert("id".to_owned(), json!(target));
    body.insert("thread".to_owned(), json!(target));
    body.insert("state".to_owned(), json!(state_label));
    if let Some(reply) = extract_reply(&records) {
        body.insert("reply".to_owned(), json!(reply));
    }
    body.insert("records".to_owned(), json!(records));
    body.insert("more".to_owned(), json!(more));
    json_response(StatusCode::OK, Value::Object(body))
}

pub(super) async fn handle_children(
    state: &AppState,
    sandbox: &SandboxRecord,
    query: &BTreeMap<String, String>,
) -> Response {
    let include_archived = flag_on(query, "archived");
    let children = match state.store.list_children(&sandbox.thread_id).await {
        Ok(items) => items,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };
    let rows = state.store.list_threads().await.unwrap_or_default();
    let mut thread_by_sandbox: HashMap<String, crate::stdb_client::ThreadRowRecord> = HashMap::new();
    for row in rows {
        if let Some(sbx) = row.sandbox_thread_id.clone() {
            thread_by_sandbox.insert(sbx, row.clone());
        }
        thread_by_sandbox.insert(row.id.clone(), row);
    }
    let mut out: Vec<Value> = Vec::new();
    for child in &children {
        let row = thread_by_sandbox.get(&child.thread_id);
        let archived = matches!(
            row.map(|r| r.status),
            Some(ThreadLifecycleState::Archived) | Some(ThreadLifecycleState::Deleted)
        );
        if archived && !include_archived {
            continue;
        }
        let title = row.and_then(|r| r.title.clone());
        let child_state = if archived {
            "archived"
        } else {
            match state.driver.status(&child.sandbox_name).await {
                Ok(SandboxState::Running) => "running",
                Ok(SandboxState::Stopped) => "stopped",
                Ok(SandboxState::Missing) => "stopped",
                Err(_) => "stopped",
            }
        };
        out.push(json!({
            "id": child.thread_id,
            "title": title,
            "state": child_state,
            "parent": child.parent_thread_id
        }));
    }
    let mut resp = Map::new();
    resp.insert("thread".to_owned(), json!(sandbox.thread_id));
    if query.contains_key("archived") {
        resp.insert("archived".to_owned(), json!(include_archived));
    }
    resp.insert("children".to_owned(), Value::Array(out));
    json_response(StatusCode::OK, Value::Object(resp))
}

