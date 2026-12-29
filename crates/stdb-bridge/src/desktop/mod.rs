mod antigravity;
mod automations;
mod codex;
mod environment;
mod logins;
mod machines;
mod projects;
mod sandboxes;
mod settings;
mod wake;

use self::antigravity::handle_antigravity;
pub use self::antigravity::AgyLoginRun;
use self::automations::handle_automations;
pub use self::automations::loop_templates;
use self::codex::handle_codex_accounts;
use self::environment::handle_environment;
use self::logins::handle_logins;
use self::machines::handle_machines;
use self::projects::handle_projects;
use self::sandboxes::{handle_sandboxes, handle_vps};
pub(crate) use self::sandboxes::wake_sandbox_for_thread;
use self::settings::{handle_auto_delete, handle_handoff, handle_thread_access};
pub use self::settings::unlimited_usage_response;
use crate::AppState;
use crate::auth::authenticate_desktop;
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, Method, StatusCode};
use ring::digest::{SHA256, digest};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const MAX_DESKTOP_BODY_BYTES: usize = 2 * 1024 * 1024;

const SAAS_STUB_PATHS: &[&str] = &[
    "popups",
    "leaderboard",
    "referrals",
    "wrapped",
    "gpu",
    "gpu-offer",
    "loop-offer",
    "setup-events",
    "shares",
    "org",
    "push",
    "snippets",
    "plugins",
    "project-shares",
    "connectors",
    "decide",
    "director",
    "inference",
    "uncensored",
    "sandbox-resize",
    "setup-share",
    "project-suggest",
    "refusal-check",
    "search-rank",
    "skill-rank",
    "usage-request",
    "voice-token",
    "config",
];

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

pub fn sandbox_name_for_thread(thread_id: &str) -> String {
    let mut slug = String::with_capacity(thread_id.len());
    let mut prev_dash = false;
    for ch in thread_id.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let candidate = if slug.is_empty() {
        "room-sandbox".to_owned()
    } else {
        format!("room-{slug}")
    };
    if candidate.len() <= 62 {
        return candidate;
    }
    let hash = hex::encode(digest(&SHA256, thread_id.as_bytes()).as_ref());
    let prefix = candidate[..53].trim_end_matches('-');
    format!("{prefix}-{}", &hash[..8])
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

async fn read_json_object(body: Body) -> Result<Map<String, Value>, (StatusCode, String)> {
    let bytes = to_bytes(body, MAX_DESKTOP_BODY_BYTES)
        .await
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.".to_owned()))?;
    if bytes.is_empty() {
        return Ok(Map::new());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid JSON body.".to_owned()))?
        .trim();
    if text.is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid JSON body.".to_owned()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err((
            StatusCode::BAD_REQUEST,
            "Expected a JSON object body.".to_owned(),
        )),
    }
}

pub async fn handle_desktop_route(
    State(state): State<Arc<AppState>>,
    Path(raw_route): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let route = raw_route.trim_end_matches('/');

    if (route == "handoff" && (method == Method::GET || method == Method::POST))
        || (route == "redeem" && method == Method::POST)
    {
        return handle_handoff(&headers, &state.config);
    }

    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Unauthorized.", "code": "desktop_signed_out" }),
        );
    };

    if route == "sign-out" {
        return json_response(StatusCode::OK, json!({ "ok": true }));
    }

    if route == "connect" {
        return json_response(
            StatusCode::OK,
            json!({ "ok": true, "connected": true, "url": state.config.website_url }),
        );
    }

    if SAAS_STUB_PATHS.contains(&route) {
        return json_response(StatusCode::OK, json!({}));
    }

    let payload = if matches!(method, Method::POST | Method::PUT | Method::PATCH) {
        match read_json_object(body).await {
            Ok(map) => map,
            Err((status, msg)) => return json_response(status, json!({ "error": msg })),
        }
    } else {
        Map::new()
    };

    let result = match route {
        "projects" => handle_projects(&state, &payload).await,
        "sandboxes" => handle_sandboxes(&state, &payload).await,
        "machines" => handle_machines(&state, &payload).await,
        "vps" => handle_vps(&state, &payload)
            .await
            .map(|v| (StatusCode::OK, v)),
        "codex-accounts" => handle_codex_accounts(state.store.as_ref(), &payload).await,
        "antigravity" => handle_antigravity(&state, &payload).await,
        "logins" => handle_logins(&state, &payload).await,
        "environment" => handle_environment(&state, &payload).await,
        "automations" => handle_automations(state.store.as_ref(), &payload).await,
        "thread-access" => handle_thread_access(state.store.as_ref(), &payload).await,
        "auto-delete" => handle_auto_delete(state.store.as_ref(), &payload).await,
        "usage" => Ok((StatusCode::OK, unlimited_usage_response())),
        _ => Ok((
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown desktop route: {route}") }),
        )),
    };

    match result {
        Ok((status, body)) => json_response(status, body),
        Err(err) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err })),
    }
}
