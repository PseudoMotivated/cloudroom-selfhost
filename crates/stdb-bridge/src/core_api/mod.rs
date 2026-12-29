mod automations;
mod history;
mod relay;

pub use history::{format_chunk_filename, handle_file_upload, parse_chunk_filename};
pub use relay::{NO_SESSION, PARENT_BUSY, PARENT_ON_COMPUTER};

use self::automations::handle_automation;
use self::relay::handle_relay;
use crate::AppState;
use crate::auth::authenticate_core;
use crate::stdb_client::now_ms;
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use http::{HeaderMap, Method, StatusCode};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const MAX_JSON_BODY_BYTES: usize = 16 * 1024 * 1024;

const UNSUPPORTED_SAAS_OPS: &[&str] = &[
    "hosting",
    "storage",
    "connectors",
    "snippets",
    "mac",
    "limit",
    "child",
    "launch",
];

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn empty_response(status: StatusCode) -> Response {
    status.into_response()
}

pub fn sanitize_segment(segment: &str) -> Option<&str> {
    if segment.is_empty() || segment == "." || segment == ".." {
        return None;
    }
    if segment
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    {
        Some(segment)
    } else {
        None
    }
}

pub fn is_valid_thread_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("thr_").or_else(|| id.strip_prefix("sbx_")) else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 60
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

pub async fn handle_core_op(
    State(state): State<Arc<AppState>>,
    Path(op): Path<String>,
    method: Method,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    body: Body,
) -> Response {
    let verified = match authenticate_core(&headers, state.store.as_ref()).await {
        Ok(Some(sbx)) => sbx,
        Ok(None) => {
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "This Core is not signed in to Cloudroom." }),
            );
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };
    let sandbox = verified.record();

    if method == Method::GET && op == "records" {
        return history::handle_records(&state, sandbox, &query).await;
    }

    if method == Method::GET && op == "children" {
        let include_archived = query.get("archived").map(String::as_str) == Some("1");
        let children: Vec<Value> = match state.store.list_children(&sandbox.thread_id).await {
            Ok(items) => items
                .into_iter()
                .map(|child| {
                    json!({
                        "id": child.thread_id,
                        "title": null,
                        "state": "running",
                        "parent": child.parent_thread_id
                    })
                })
                .collect(),
            Err(err) => {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
        };
        let mut resp = Map::new();
        resp.insert("thread".to_owned(), json!(sandbox.thread_id));
        if include_archived {
            resp.insert("archived".to_owned(), json!(false));
        }
        resp.insert("children".to_owned(), Value::Array(children));
        return json_response(StatusCode::OK, Value::Object(resp));
    }

    if UNSUPPORTED_SAAS_OPS.contains(&op.as_str()) {
        return json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Operation '{op}' is not supported in self-hosted mode.") }),
        );
    }

    if method != Method::POST {
        return json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "Method not allowed." }),
        );
    }

    let raw = match to_bytes(body, MAX_JSON_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "Request body too large." }),
            );
        }
    };
    let payload: Value = if raw.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid JSON body." }),
                );
            }
        }
    };

    match op.as_str() {
        "uploads" => history::handle_uploads(sandbox, &headers, &payload),
        "diagnostics" => {
            let Some(items) = payload.as_array() else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Expected a JSON array of diagnostics." }),
                );
            };
            if !items.is_empty()
                && let Err(err) = state
                    .store
                    .append_diagnostic(&sandbox.store_id, "diagnostics", &payload.to_string())
                    .await
            {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
            json_response(StatusCode::OK, json!({ "saved": items.len() }))
        }
        "report" => {
            let Some(mut obj) = payload.as_object().cloned() else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Invalid report payload." }),
                );
            };
            obj.insert("threadId".to_owned(), json!(sandbox.thread_id));
            obj.insert("receivedAt".to_owned(), json!(now_ms()));
            if let Err(err) = state
                .store
                .append_diagnostic(&sandbox.store_id, "report", &Value::Object(obj).to_string())
                .await
            {
                return json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": err.to_string() }),
                );
            }
            json_response(StatusCode::OK, json!({ "sent": true }))
        }
        "thread" => history::handle_thread(&state, sandbox, &payload).await,
        "relay" => {
            let (status, body) = handle_relay(&state, &verified, &payload).await;
            json_response(status, body)
        }
        "automation" => {
            let (status, body) = handle_automation(&state, &verified, &payload).await;
            json_response(status, body)
        }
        "push" => json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "Push notifications are not supported in self-hosted mode." }),
        ),
        _ => json_response(StatusCode::NOT_FOUND, json!({ "error": "Not found." })),
    }
}
