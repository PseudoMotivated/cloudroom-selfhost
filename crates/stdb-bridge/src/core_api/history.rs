use super::{empty_response, json_response, percent_encode_segment, sanitize_segment};
use crate::AppState;
use crate::auth::safe_equal;
use crate::history_codec::{decode_records, format_chunk_filename, parse_chunk_filename};
use crate::stdb_client::{HistoryChunk, SandboxRecord, StoreError};
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query, State};
use axum::response::Response;
use cloudroom_host_state::now_ms;
use cloudroom_selfhost_protocol::SandboxLifecycle;
use http::{HeaderMap, Method, StatusCode};
use ring::hmac;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const MAX_UPLOAD_BODY_BYTES: usize = 64 * 1024 * 1024;
const UPLOAD_SIG_PARAM: &str = "sig";
const UPLOAD_SIG_DOMAIN: &str = "cloudroom-history-upload-v1";

fn upload_signing_message(store_id: &str, session_id: &str, filename: &str) -> String {
    format!("{UPLOAD_SIG_DOMAIN}\n{store_id}/{session_id}/{filename}")
}

fn sign_upload(core_token: &str, store_id: &str, session_id: &str, filename: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, core_token.as_bytes());
    let message = upload_signing_message(store_id, session_id, filename);
    hex::encode(hmac::sign(&key, message.as_bytes()).as_ref())
}

fn verify_upload_sig(
    core_token: &str,
    store_id: &str,
    session_id: &str,
    filename: &str,
    presented_hex: &str,
) -> bool {
    let Ok(tag) = hex::decode(presented_hex) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, core_token.as_bytes());
    let message = upload_signing_message(store_id, session_id, filename);
    hmac::verify(&key, message.as_bytes(), &tag).is_ok()
}

fn verify_bearer_token(headers: &HeaderMap, expected_token: &str) -> bool {
    let Some(header) = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    else {
        return false;
    };
    let prefix = "bearer ";
    if header.len() < prefix.len() || !header[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return false;
    }
    let presented = header[prefix.len()..].trim();
    !presented.is_empty() && safe_equal(presented, expected_token)
}

fn is_upload_authorized(
    headers: &HeaderMap,
    query: &BTreeMap<String, String>,
    sandbox: &SandboxRecord,
    safe_session: &str,
    filename: &str,
) -> bool {
    if sandbox.core_token.is_empty() {
        return false;
    }
    if let Some(sig) = query.get(UPLOAD_SIG_PARAM)
        && verify_upload_sig(
            &sandbox.core_token,
            &sandbox.store_id,
            safe_session,
            filename,
            sig,
        )
    {
        return true;
    }
    verify_bearer_token(headers, &sandbox.core_token)
}

pub async fn handle_file_upload(
    State(state): State<Arc<AppState>>,
    Path((store, session, file)): Path<(String, String, String)>,
    Query(query): Query<BTreeMap<String, String>>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if method != Method::PUT {
        return json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "Method not allowed." }),
        );
    }

    let Some(safe_store) = sanitize_segment(&store) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid file path." }),
        );
    };
    let Some(safe_session) = sanitize_segment(&session) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid file path." }),
        );
    };
    let Some((first_seq, last_seq)) = parse_chunk_filename(&file) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid file path." }),
        );
    };

    let sandbox = match state.store.get_sandbox_by_store(safe_store).await {
        Ok(Some(sbx)) => sbx,
        Ok(None) => {
            return json_response(StatusCode::NOT_FOUND, json!({ "error": "Unknown store." }));
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };

    if !is_upload_authorized(&headers, &query, &sandbox, safe_session, &file) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Unauthorized." }),
        );
    }

    let data = match to_bytes(body, MAX_UPLOAD_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "Chunk too large." }),
            );
        }
    };

    let if_none_match_star = headers
        .get(http::header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim() == "*");

    let chunk = HistoryChunk {
        chunk_key: format!("{safe_store}/{safe_session}/{file}"),
        store_id: safe_store.to_owned(),
        session_id: safe_session.to_owned(),
        first_seq,
        last_seq,
        gzip_bytes: data.to_vec(),
    };

    match state
        .store
        .put_history_chunk(chunk, if_none_match_star)
        .await
    {
        Ok(()) => empty_response(StatusCode::OK),
        Err(StoreError::ChunkExists(_)) => empty_response(StatusCode::PRECONDITION_FAILED),
        Err(err) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": err.to_string() }),
        ),
    }
}

pub(super) async fn handle_records(
    state: &AppState,
    sandbox: &SandboxRecord,
    query: &BTreeMap<String, String>,
) -> Response {
    let session = query.get("session").map(String::as_str).unwrap_or("");
    let Some(safe_session) = sanitize_segment(session) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid session." }),
        );
    };
    let after: u64 = match query
        .get("after")
        .map(String::as_str)
        .unwrap_or("0")
        .parse()
    {
        Ok(n) => n,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid pagination parameters." }),
            );
        }
    };
    let limit: usize = match query
        .get("limit")
        .map(String::as_str)
        .unwrap_or("1000")
        .parse()
    {
        Ok(n) if n >= 1 => n,
        _ => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid pagination parameters." }),
            );
        }
    };
    let chunks = match state
        .store
        .list_history_chunks(&sandbox.store_id, safe_session)
        .await
    {
        Ok(c) => c,
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
    };
    match decode_records(chunks, after, limit) {
        Ok((records, more)) => {
            json_response(StatusCode::OK, json!({ "records": records, "more": more }))
        }
        Err(err) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err })),
    }
}

pub(super) fn handle_uploads(
    sandbox: &SandboxRecord,
    headers: &HeaderMap,
    payload: &Value,
) -> Response {
    let Some(chunks) = payload.get("chunks").and_then(Value::as_array) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid chunks payload." }),
        );
    };
    let Some(host) = headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing Host header." }),
        );
    };
    let proto = if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "https")
    {
        "https"
    } else {
        "http"
    };
    let mut uploads = Vec::with_capacity(chunks.len());
    for item in chunks {
        let Some(session) = item
            .get("session")
            .and_then(Value::as_str)
            .and_then(sanitize_segment)
        else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid chunk descriptor." }),
            );
        };
        let Some(first) = item.get("first").and_then(Value::as_u64) else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid chunk descriptor." }),
            );
        };
        let Some(last) = item
            .get("last")
            .and_then(Value::as_u64)
            .filter(|l| *l >= first)
        else {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid chunk descriptor." }),
            );
        };
        let filename = format_chunk_filename(first, last);
        let sig = sign_upload(&sandbox.core_token, &sandbox.store_id, session, &filename);
        uploads.push(json!({
            "url": format!(
                "{proto}://{host}/files/{}/{}/{filename}?{UPLOAD_SIG_PARAM}={sig}",
                percent_encode_segment(&sandbox.store_id),
                percent_encode_segment(session)
            )
        }));
    }
    json_response(StatusCode::OK, json!({ "uploads": uploads }))
}

pub(super) async fn handle_thread(
    state: &AppState,
    sandbox: &SandboxRecord,
    payload: &Value,
) -> Response {
    let Some(mut obj) = payload.as_object().cloned() else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid thread payload." }),
        );
    };
    let Some(req_session) = obj
        .get("session")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
    else {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid thread payload." }),
        );
    };
    let current_session = sandbox.session_id();
    let next_session = obj
        .get("continue")
        .and_then(Value::as_object)
        .and_then(|step| step.get("session"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    if let Some(ref next) = next_session
        && current_session == Some(next.as_str())
    {
        return json_response(StatusCode::OK, json!({ "applied": true }));
    }
    if current_session != Some(req_session.as_str()) {
        return json_response(
            StatusCode::CONFLICT,
            json!({ "error": "This session is not the thread's." }),
        );
    }
    if let Some(ref next) = next_session
        && let Err(err) = state
            .store
            .update_sandbox_state(
                &sandbox.thread_id,
                sandbox.desired_state,
                SandboxLifecycle::Running(Some(next.clone())),
            )
            .await
    {
        return json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": err.to_string() }),
        );
    }
    obj.insert("threadId".to_owned(), json!(sandbox.thread_id));
    obj.insert("receivedAt".to_owned(), json!(now_ms()));
    let _ = state
        .store
        .append_diagnostic(&sandbox.store_id, "thread", &Value::Object(obj).to_string())
        .await;
    json_response(StatusCode::OK, json!({ "applied": true }))
}
