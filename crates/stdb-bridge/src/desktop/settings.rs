use super::json_response;
use crate::auth::verify_bootstrap_auth;
use crate::config::BridgeConfig;
use crate::stdb_client::{SpacetimeStore, StoreError};
use axum::response::Response;
use cloudroom_selfhost_protocol::{AutoDeletePolicy, ThreadAccessLevel};
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value, json};

pub fn unlimited_usage_response() -> Value {
    json!({
        "plan": "self-hosted",
        "credits": 0,
        "credits_limit": 999_999,
        "resets_at": null,
        "extra_credits": 0,
        "extra_credits_total": 0,
        "call_eligible": true,
        "threads_left": 999_999,
        "threads_hour_left": 999_999,
        "recheck_seconds": 600,
        "burning": []
    })
}

fn build_handoff_response(config: &BridgeConfig) -> Value {
    json!({
        "account": {
            "id": config.account_id,
            "email": config.account_email
        },
        "sandboxes": {
            "token": config.desktop_token
        }
    })
}

pub(super) fn handle_handoff(headers: &HeaderMap, config: &BridgeConfig) -> Response {
    if !verify_bootstrap_auth(headers, config) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Bootstrap token required.", "code": "bootstrap_unauthorized" }),
        );
    }
    json_response(StatusCode::OK, build_handoff_response(config))
}

pub(super) async fn get_settings(store: &SpacetimeStore) -> Result<Map<String, Value>, StoreError> {
    let raw = store.get_config("settings").await?;
    let Some(raw) = raw else {
        return Ok(Map::new());
    };
    Ok(serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default())
}

pub(super) async fn patch_settings(
    store: &SpacetimeStore,
    patch: Map<String, Value>,
) -> Result<Map<String, Value>, StoreError> {
    let mut current = get_settings(store).await?;
    for (k, v) in patch {
        current.insert(k, v);
    }
    let encoded = serde_json::to_string(&Value::Object(current.clone()))?;
    store.set_config("settings", &encoded).await?;
    Ok(current)
}

pub(super) async fn handle_thread_access(
    store: &SpacetimeStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = get_settings(store).await.map_err(|e| e.to_string())?;
    let current = settings
        .get("threadAccessLevel")
        .and_then(Value::as_str)
        .and_then(|s| ThreadAccessLevel::parse(s).ok())
        .unwrap_or(ThreadAccessLevel::Full);
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    if action == "get" {
        return Ok((StatusCode::OK, json!({ "level": current.as_str() })));
    }
    let raw_requested = body.get("level").and_then(Value::as_str).unwrap_or("");
    let Ok(requested) = ThreadAccessLevel::parse(raw_requested) else {
        return Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid thread access level." }),
        ));
    };
    let next = if action == "lower" {
        current.lower_to(requested)
    } else {
        requested
    };
    let mut patch = Map::new();
    patch.insert("threadAccessLevel".to_owned(), json!(next.as_str()));
    patch_settings(store, patch)
        .await
        .map_err(|e| e.to_string())?;
    Ok((StatusCode::OK, json!({ "level": next.as_str() })))
}

pub(super) async fn handle_auto_delete(
    store: &SpacetimeStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = get_settings(store).await.map_err(|e| e.to_string())?;
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    if action == "deleted" {
        return Ok((StatusCode::OK, json!({ "threads": [] })));
    }
    if action == "set" {
        let days_val = body.get("days").unwrap_or(&Value::Null);
        let Ok(policy) = AutoDeletePolicy::from_json(days_val) else {
            return Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid auto-delete days value." }),
            ));
        };
        let encoded = policy.to_json();
        let mut patch = Map::new();
        patch.insert("autoDeleteDays".to_owned(), encoded.clone());
        patch_settings(store, patch)
            .await
            .map_err(|e| e.to_string())?;
        return Ok((
            StatusCode::OK,
            json!({ "days": encoded, "kept": null, "plan": null, "upgrade": null }),
        ));
    }
    let policy = settings
        .get("autoDeleteDays")
        .and_then(|v| AutoDeletePolicy::from_json(v).ok())
        .unwrap_or(AutoDeletePolicy::Never);
    Ok((
        StatusCode::OK,
        json!({ "days": policy.to_json(), "kept": null, "plan": null, "upgrade": null }),
    ))
}
