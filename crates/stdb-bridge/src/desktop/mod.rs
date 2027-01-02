mod automations;
mod environment;
mod machines;
mod projects;
mod sandboxes;
mod settings;

use self::automations::handle_automations;
pub use self::automations::loop_templates;
use self::environment::handle_environment;
use self::machines::handle_machines;
use self::projects::handle_projects;
use self::sandboxes::{handle_sandboxes, handle_vps};
use self::settings::{handle_auto_delete, handle_handoff, handle_thread_access};
use crate::AppState;
use crate::auth::authenticate_desktop;
use crate::credentials::{handle_antigravity, handle_codex_accounts, handle_logins};
use crate::http_util::{
    json_response_no_store as json_response, non_empty_str, read_json_object,
    unlimited_usage_response,
};
pub use crate::http_util::sandbox_name_for_thread;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use http::{HeaderMap, Method, StatusCode};
use serde_json::{Map, json};
use std::sync::Arc;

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
        "codex-accounts" => handle_codex_accounts(&state, &payload).await,
        "antigravity" => handle_antigravity(&state, &payload).await,
        "logins" => handle_logins(&state, &payload).await,
        "environment" => {
            let writer = state.authority.lock().await;
            handle_environment(&state, &payload, &writer).await
        }
        "automations" => {
            let _writer = state.authority.lock().await;
            handle_automations(state.store.as_ref(), &payload).await
        }
        "thread-access" => {
            let _writer = state.authority.lock().await;
            handle_thread_access(state.store.as_ref(), &payload).await
        }
        "auto-delete" => {
            let _writer = state.authority.lock().await;
            handle_auto_delete(state.store.as_ref(), &payload).await
        }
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
