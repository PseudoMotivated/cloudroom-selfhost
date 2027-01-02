use axum::Json;
use axum::body::{Body, to_bytes};
use axum::response::{IntoResponse, Response};
use cloudroom_host_state::sha256_hex;
use http::StatusCode;
use serde_json::{Map, Value, json};

pub const MAX_DESKTOP_BODY_BYTES: usize = 2 * 1024 * 1024;

pub fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

pub fn json_response_no_store(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

pub fn empty_response(status: StatusCode) -> Response {
    status.into_response()
}

pub fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub async fn read_json_object(body: Body) -> Result<Map<String, Value>, (StatusCode, String)> {
    let bytes = to_bytes(body, MAX_DESKTOP_BODY_BYTES)
        .await
        .map_err(|_| {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "Request body too large.".to_owned(),
            )
        })?;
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
    let hash = sha256_hex(thread_id.as_bytes());
    let prefix = candidate[..53].trim_end_matches('-');
    format!("{prefix}-{}", &hash[..8])
}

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
