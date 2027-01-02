use super::{json_response, query};
use crate::AppState;
use crate::activation::{Request, activate, requested};
use crate::stdb_client::{SandboxRecord, ThreadLifecycleState, ThreadRowRecord};
use axum::response::Response;
use cloudroom_host_state::{now_ms, sha256_hex};
use cloudroom_selfhost_protocol::{DesiredSandboxState, SandboxLifecycle};
use http::StatusCode;
use serde_json::{Map, Value, json};

fn derive_thread_id(kind: &str, sender: &str, request_id: &str) -> String {
    let hash = sha256_hex(format!("{kind}:{sender}:{request_id}").as_bytes());
    format!("thr_{}", &hash[..16])
}

fn str_field(body: &Map<String, Value>, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

async fn resolve_project(
    state: &AppState,
    requested: Option<&str>,
    catalog: &Map<String, Value>,
) -> (String, Option<String>, Option<String>, Option<String>) {
    let projects = state.store.list_projects().await.unwrap_or_default();
    let mut project_id = "personal".to_owned();
    let mut harness: Option<String> = None;
    let mut model: Option<String> = None;
    let mut reasoning: Option<String> = None;
    if let Some(want) = requested.filter(|s| !s.is_empty()) {
        let mut found: Option<String> = None;
        for project in &projects {
            if project.id == want || project.name == want || project.repo_url.as_deref() == Some(want) {
                found = Some(project.id.clone());
                break;
            }
        }
        if found.is_none() {
            for (id, entry) in catalog.iter() {
                let name = entry.get("name").and_then(Value::as_str);
                if id == want || name == Some(want) {
                    found = Some(id.clone());
                    break;
                }
            }
        }
        project_id = found.unwrap_or_else(|| want.to_owned());
    }
    if let Some(entry) = catalog.get(&project_id) {
        harness = entry
            .get("default_harness")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        model = entry
            .get("default_model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        reasoning = entry
            .get("default_reasoning")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    (project_id, harness, model, reasoning)
}

struct SessionSpec {
    request_id: String,
    harness: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    prompt: Option<String>,
}

async fn create_core_session(
    state: &AppState,
    sandbox: &SandboxRecord,
    spec: &SessionSpec,
) -> Result<String, (StatusCode, String)> {
    let mut payload = Map::new();
    payload.insert("request_id".to_owned(), json!(spec.request_id));
    if let Some(v) = &spec.harness {
        payload.insert("harness".to_owned(), json!(v));
    }
    if let Some(v) = &spec.model {
        payload.insert("model".to_owned(), json!(v));
    }
    if let Some(v) = &spec.reasoning {
        payload.insert("reasoning".to_owned(), json!(v));
    }
    let url = format!("{}/v1/sessions", sandbox.core_url.trim_end_matches('/'));
    let response = state
        .http
        .post(&url)
        .bearer_auth(&sandbox.core_token)
        .json(&Value::Object(payload))
        .send()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("Could not reach sandbox Core: {e}")))?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(ToOwned::to_owned))
            .unwrap_or_else(|| format!("Sandbox Core returned {status}."));
        return Err((
            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            message,
        ));
    }
    let parsed: Value = serde_json::from_str(&text).map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            format!("Sandbox Core returned an invalid response: {e}"),
        )
    })?;
    parsed
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            (
                StatusCode::BAD_GATEWAY,
                "Sandbox Core gave no session ID.".to_owned(),
            )
        })
}

async fn spawn_thread(
    state: &AppState,
    sender: &SandboxRecord,
    payload: &Value,
    is_child: bool,
) -> Response {
    let Some(body) = payload.as_object() else {
        return json_response(StatusCode::BAD_REQUEST, json!({ "error": "Invalid payload." }));
    };
    let Some(request_id) = str_field(body, "request_id") else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing request_id." }),
        );
    };
    let kind = if is_child { "child" } else { "launch" };
    let thread_id = derive_thread_id(kind, &sender.thread_id, &request_id);
    if let Ok(Some(existing)) = state.store.get_sandbox(&thread_id).await
        && existing.session_id().is_some_and(|s| !s.is_empty())
    {
        return json_response(StatusCode::OK, json!({ "id": thread_id, "started": true }));
    }
    let catalog = query::load_catalog(state).await;
    let parent_project = if is_child {
        let rows = state.store.list_threads().await.unwrap_or_default();
        rows.iter()
            .find(|r| r.id == sender.thread_id || r.sandbox_thread_id.as_deref() == Some(sender.thread_id.as_str()))
            .map(|r| r.project_id.clone())
    } else {
        None
    };
    let requested_project = str_field(body, "project").or(parent_project);
    let (project_id, default_harness, default_model, default_reasoning) =
        resolve_project(state, requested_project.as_deref(), &catalog).await;
    let harness = str_field(body, "harness")
        .or_else(|| str_field(body, "provider"))
        .or(default_harness);
    let model = str_field(body, "model").or(default_model);
    let reasoning = str_field(body, "reasoning").or(default_reasoning);
    let title = str_field(body, "title");
    let prompt = str_field(body, "prompt");
    let parent = if is_child {
        Some(sender.thread_id.clone())
    } else {
        None
    };
    let access = match requested(body).and_then(|request| sender.access.delegate(request)) {
        Ok(access) => access,
        Err(error) => return json_response(StatusCode::BAD_REQUEST, json!({ "error": error })),
    };
    let request = Request::Open {
        access,
        parent: parent.clone(),
        session: None,
    };
    let sandbox = match activate(state, &thread_id, request).await {
        Ok(ready) => ready.record,
        Err(error) => return json_response(StatusCode::BAD_GATEWAY, json!({ "error": error })),
    };
    let spec = SessionSpec {
        request_id: format!("{kind}_{request_id}"),
        harness: harness.clone(),
        model: model.clone(),
        reasoning: reasoning.clone(),
        prompt: prompt.clone(),
    };
    let session_id = match create_core_session(state, &sandbox, &spec).await {
        Ok(id) => id,
        Err((status, message)) => return json_response(status, json!({ "error": message })),
    };
    if let Some(prompt_text) = spec.prompt.filter(|s| !s.trim().is_empty()) {
        let relay_url = format!(
            "{}/v1/sessions/{}/relay",
            sandbox.core_url.trim_end_matches('/'),
            super::percent_encode_segment(&session_id)
        );
        let http = state.http.clone();
        let core_token = sandbox.core_token.clone();
        let req_id = format!("{}_prompt", spec.request_id);
        tokio::spawn(async move {
            let body = json!({
                "request_id": req_id,
                "action": "tell",
                "text": prompt_text,
            });
            for _ in 0..20 {
                match http
                    .post(&relay_url)
                    .bearer_auth(&core_token)
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => break,
                    _ => tokio::time::sleep(std::time::Duration::from_millis(500)).await,
                }
            }
        });
    }
    if let Err(err) = state
        .store
        .update_sandbox_state(
            &thread_id,
            DesiredSandboxState::Running,
            SandboxLifecycle::Running(Some(session_id.clone())),
        )
        .await
    {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": err.to_string() }),
        );
    }
    let now = now_ms();
    let thread_row = ThreadRowRecord {
        id: thread_id.clone(),
        project_id: project_id.clone(),
        title: title.clone(),
        status: ThreadLifecycleState::Active,
        parent_thread_id: parent.clone(),
        sandbox_thread_id: Some(thread_id.clone()),
        created_at_ms: now,
        updated_at_ms: now,
    };
    if let Err(err) = state.store.upsert_thread_row(thread_row).await {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": err.to_string() }),
        );
    }
    json_response(StatusCode::OK, json!({ "id": thread_id, "started": true }))
}

pub(super) async fn handle_launch(
    state: &AppState,
    sender: &SandboxRecord,
    payload: &Value,
) -> Response {
    spawn_thread(state, sender, payload, false).await
}

pub(super) async fn handle_child(
    state: &AppState,
    sender: &SandboxRecord,
    payload: &Value,
) -> Response {
    spawn_thread(state, sender, payload, true).await
}
