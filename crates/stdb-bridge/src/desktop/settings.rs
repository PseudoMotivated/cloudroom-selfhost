use crate::auth::verify_bootstrap_auth;
use crate::config::BridgeConfig;
use crate::http_util::json_response_no_store as json_response;
use crate::stdb_client::SpacetimeStore;
use axum::response::Response;
use cloudroom_selfhost_protocol::{AutoDeletePolicy, ThreadAccessLevel};
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value, json};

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

pub(super) async fn handle_thread_access(
    store: &SpacetimeStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = store.get_settings().await.map_err(|e| e.to_string())?;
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
    store
        .patch_settings(patch)
        .await
        .map_err(|e| e.to_string())?;
    Ok((StatusCode::OK, json!({ "level": next.as_str() })))
}

pub(super) async fn handle_auto_delete(
    store: &SpacetimeStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = store.get_settings().await.map_err(|e| e.to_string())?;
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
        store
            .patch_settings(patch)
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
