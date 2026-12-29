use super::{empty_response, json_response, percent_encode_segment, sanitize_segment};
use crate::AppState;
use crate::stdb_client::{HistoryChunk, SandboxRecord, StoreError, now_ms};
use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::response::Response;
use cloudroom_selfhost_protocol::SandboxLifecycle;
use flate2::read::GzDecoder;
use http::{HeaderMap, Method, StatusCode};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;

const MAX_UPLOAD_BODY_BYTES: usize = 64 * 1024 * 1024;

pub fn parse_chunk_filename(filename: &str) -> Option<(u64, u64)> {
    let stem = filename.strip_suffix(".jsonl.gz")?;
    let (first_s, last_s) = stem.split_once('-')?;
    if first_s.is_empty()
        || first_s.len() > 20
        || last_s.is_empty()
        || last_s.len() > 20
        || !first_s.bytes().all(|b| b.is_ascii_digit())
        || !last_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let first: u64 = first_s.parse().ok()?;
    let last: u64 = last_s.parse().ok()?;
    if first > last {
        return None;
    }
    Some((first, last))
}

pub fn format_chunk_filename(first: u64, last: u64) -> String {
    format!("{first:020}-{last:020}.jsonl.gz")
}

pub async fn handle_file_upload(
    State(state): State<Arc<AppState>>,
    Path((store, session, file)): Path<(String, String, String)>,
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

    match state.store.get_sandbox_by_store(safe_store).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return json_response(StatusCode::NOT_FOUND, json!({ "error": "Unknown store." }));
        }
        Err(err) => {
            return json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err.to_string() }),
            );
        }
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

pub(crate) fn decode_records(
    chunks: Vec<HistoryChunk>,
    after: u64,
    limit: usize,
) -> Result<(Vec<Value>, bool), String> {
    let mut sorted = chunks;
    sorted.sort_by(|a, b| {
        (a.first_seq, a.last_seq, &a.chunk_key).cmp(&(b.first_seq, b.last_seq, &b.chunk_key))
    });

    let mut found: BTreeMap<u64, Value> = BTreeMap::new();
    for chunk in sorted {
        let mut decoder = GzDecoder::new(chunk.gzip_bytes.as_slice());
        let mut text = String::new();
        decoder
            .read_to_string(&mut text)
            .map_err(|e| format!("failed to gunzip chunk {}: {e}", chunk.chunk_key))?;
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let record: Value = serde_json::from_str(line)
                .map_err(|e| format!("invalid JSONL record in {}: {e}", chunk.chunk_key))?;
            if let Some(seq) = record.get("sequence").and_then(Value::as_u64) {
                found.entry(seq).or_insert(record);
            }
        }
    }

    let safe_limit = limit.clamp(1, 10_000);
    let mut matched: Vec<Value> = found
        .into_iter()
        .filter(|(seq, _)| *seq > after)
        .map(|(_, rec)| rec)
        .collect();
    let more = matched.len() > safe_limit;
    matched.truncate(safe_limit);
    Ok((matched, more))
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
        uploads.push(json!({
            "url": format!(
                "{proto}://{host}/files/{}/{}/{filename}",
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
