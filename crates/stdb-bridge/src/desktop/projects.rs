use super::non_empty_str;
use crate::AppState;
use crate::stdb_client::ProjectRecord;
use cloudroom_host_state::now_ms;
use http::StatusCode;
use serde_json::{Map, Value, json};

async fn load_project_catalog(state: &AppState) -> Map<String, Value> {
    let raw = match state.store.get_config("project_catalog").await {
        Ok(Some(raw)) => raw,
        _ => return Map::new(),
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

async fn save_project_catalog(state: &AppState, catalog: &Map<String, Value>) -> Result<(), String> {
    let encoded = serde_json::to_string(&Value::Object(catalog.clone())).map_err(|e| e.to_string())?;
    state
        .store
        .set_config("project_catalog", &encoded)
        .await
        .map_err(|e| e.to_string())
}

fn catalog_entry(item: &Map<String, Value>) -> Value {
    let mut entry = Map::new();
    for key in [
        "name",
        "repository",
        "folder",
        "workspace",
        "default_harness",
        "default_model",
        "default_reasoning",
    ] {
        match item.get(key) {
            Some(v) => {
                entry.insert(key.to_owned(), v.clone());
            }
            None => {
                entry.insert(key.to_owned(), Value::Null);
            }
        }
    }
    entry.insert(
        "start".to_owned(),
        item.get("start").cloned().unwrap_or_else(|| json!({})),
    );
    if let Some(env) = item.get("env") {
        entry.insert("env".to_owned(), env.clone());
    }
    Value::Object(entry)
}

async fn upsert_one_project(
    state: &AppState,
    catalog: &mut Map<String, Value>,
    item: &Map<String, Value>,
) -> Result<(), String> {
    let Some(project_id) = non_empty_str(item.get("project_id"))
        .or_else(|| non_empty_str(item.get("id")))
    else {
        return Ok(());
    };
    let name = non_empty_str(item.get("name")).unwrap_or_else(|| project_id.clone());
    let repository = item
        .get("repository")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let now = now_ms();
    state
        .store
        .upsert_project(ProjectRecord {
            id: project_id.clone(),
            name,
            repo_url: repository,
            default_branch: None,
            created_at_ms: now,
            updated_at_ms: now,
        })
        .await
        .map_err(|e| e.to_string())?;
    catalog.insert(project_id, catalog_entry(item));
    Ok(())
}

fn project_view(project: &ProjectRecord, catalog: &Map<String, Value>) -> Value {
    let entry = catalog.get(&project.id);
    let pick = |key: &str| -> Value {
        entry
            .and_then(|e| e.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let repository = project
        .repo_url
        .clone()
        .map(Value::String)
        .unwrap_or_else(|| pick("repository"));
    json!({
        "project_id": project.id,
        "id": project.id,
        "name": project.name,
        "repository": repository,
        "folder": pick("folder"),
        "workspace": pick("workspace"),
        "default_harness": pick("default_harness"),
        "default_model": pick("default_model"),
        "default_reasoning": pick("default_reasoning"),
        "start": entry.and_then(|e| e.get("start")).cloned().unwrap_or_else(|| json!({}))
    })
}

async fn list_project_views(state: &AppState) -> Result<Vec<Value>, String> {
    let catalog = load_project_catalog(state).await;
    let projects = state.store.list_projects().await.map_err(|e| e.to_string())?;
    let mut views: Vec<Value> = projects.iter().map(|p| project_view(p, &catalog)).collect();
    let known: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    for (id, entry) in &catalog {
        if known.contains(id) {
            continue;
        }
        views.push(json!({
            "project_id": id,
            "id": id,
            "name": entry.get("name").cloned().unwrap_or(Value::Null),
            "repository": entry.get("repository").cloned().unwrap_or(Value::Null),
            "folder": entry.get("folder").cloned().unwrap_or(Value::Null),
            "workspace": entry.get("workspace").cloned().unwrap_or(Value::Null),
            "default_harness": entry.get("default_harness").cloned().unwrap_or(Value::Null),
            "default_model": entry.get("default_model").cloned().unwrap_or(Value::Null),
            "default_reasoning": entry.get("default_reasoning").cloned().unwrap_or(Value::Null),
            "start": entry.get("start").cloned().unwrap_or_else(|| json!({}))
        }));
    }
    Ok(views)
}

pub(super) async fn handle_projects(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("list");
    match action {
        "sync" => {
            let Some(items) = body.get("projects").and_then(Value::as_array) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing projects array." }),
                ));
            };
            let mut catalog = load_project_catalog(state).await;
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                upsert_one_project(state, &mut catalog, obj).await?;
            }
            save_project_catalog(state, &catalog).await?;
            Ok((StatusCode::OK, json!({ "projects": list_project_views(state).await? })))
        }
        "upsert" => {
            let Some(obj) = body
                .get("project")
                .and_then(Value::as_object)
                .or_else(|| body.get("projects").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_object))
            else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing project." }),
                ));
            };
            let obj = obj.clone();
            let mut catalog = load_project_catalog(state).await;
            upsert_one_project(state, &mut catalog, &obj).await?;
            save_project_catalog(state, &catalog).await?;
            Ok((StatusCode::OK, json!({ "projects": list_project_views(state).await? })))
        }
        "delete" => {
            if let Some(project_id) = non_empty_str(body.get("project_id"))
                .or_else(|| non_empty_str(body.get("id")))
            {
                let mut catalog = load_project_catalog(state).await;
                catalog.remove(&project_id);
                save_project_catalog(state, &catalog).await?;
            }
            Ok((StatusCode::OK, json!({ "projects": list_project_views(state).await? })))
        }
        _ => Ok((StatusCode::OK, json!({ "projects": list_project_views(state).await? }))),
    }
}
