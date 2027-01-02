use super::{is_valid_thread_id, percent_encode_segment};
use crate::AppState;
use crate::activation::{Request, WakeSource, activate};
use crate::auth::VerifiedCoreSandbox;
use crate::stdb_client::SandboxRecord;
use cloudroom_host_state::now_ms;
use cloudroom_selfhost_protocol::{RelayAction, RelayDeliveryState, ThreadAccessLevel};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::time::Duration;

pub const PARENT_ON_COMPUTER: &str = "Not delivered: your parent runs on the user's computer, which this message can't reach. It still gets your reply when this turn ends.";
pub const PARENT_BUSY: &str =
    "The other thread's Cloudroom is busy or updating. Try again shortly.";
pub const NO_SESSION: &str =
    "It has no agent session yet: its setup is still running, or it failed.";

struct Destination {
    thread_id: String,
    parent_thread_id: Option<String>,
    store_id: String,
    session: Option<String>,
}

enum RelayTarget {
    Sandbox(Destination),
    MissingParent,
    MissingTarget,
}

async fn resolve_relay_target(
    state: &AppState,
    sender: &SandboxRecord,
    action: RelayAction,
    obj: &Map<String, Value>,
) -> Result<RelayTarget, String> {
    let is_report = action == RelayAction::Report;
    let explicit_thread = obj.get("thread").and_then(Value::as_str);
    let points_to_parent = is_report
        || obj.get("parent").and_then(Value::as_bool) == Some(true)
        || explicit_thread == Some("parent");
    let is_parent = points_to_parent
        || (sender.parent_thread_id.is_some()
            && sender.parent_thread_id.as_deref() == explicit_thread);

    let target_thread_id = if points_to_parent {
        sender.parent_thread_id.as_deref()
    } else {
        explicit_thread
    };

    let Some(target_thread_id) = target_thread_id else {
        return Ok(if is_parent {
            RelayTarget::MissingParent
        } else {
            RelayTarget::MissingTarget
        });
    };

    if let Some(record) = state
        .store
        .get_sandbox(target_thread_id)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(RelayTarget::Sandbox(Destination {
            session: record.session_id().map(str::to_owned),
            thread_id: record.thread_id,
            parent_thread_id: record.parent_thread_id,
            store_id: record.store_id,
        }));
    }
    if let Some(policy) = state.store.policy(target_thread_id).await? {
        return Ok(RelayTarget::Sandbox(Destination {
            session: policy.session,
            thread_id: target_thread_id.to_owned(),
            parent_thread_id: policy.parent,
            store_id: policy.store,
        }));
    }
    Ok(if is_parent {
        RelayTarget::MissingParent
    } else {
        RelayTarget::MissingTarget
    })
}

fn relay_is_write(action: RelayAction) -> bool {
    matches!(
        action,
        RelayAction::Tell
            | RelayAction::Stop
            | RelayAction::Compact
            | RelayAction::QueueDelete
            | RelayAction::QueueClear
            | RelayAction::Archive
    )
}

async fn relay_access_allowed(
    state: &AppState,
    sender: &SandboxRecord,
    target: &Destination,
    action: RelayAction,
) -> bool {
    if sender.thread_id == target.thread_id {
        return true;
    }
    let parent_child = target.parent_thread_id.as_deref() == Some(sender.thread_id.as_str())
        || sender.parent_thread_id.as_deref() == Some(target.thread_id.as_str());
    if action == RelayAction::Report
        && sender.parent_thread_id.as_deref() == Some(target.thread_id.as_str())
    {
        return true;
    }
    let raw = match state.store.get_config("settings").await {
        Ok(Some(raw)) => raw,
        Ok(None) => return true,
        Err(_) => return false,
    };
    let settings: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let Some(level_raw) = settings.get("threadAccessLevel") else {
        return true;
    };
    let Some(level_str) = level_raw.as_str() else {
        return false;
    };
    let lowered = level_str.trim().to_ascii_lowercase();
    match lowered.as_str() {
        "full" | "all" => true,
        "off" | "none" | "own" => false,
        "project" => {
            if parent_child {
                return true;
            }
            let Ok(threads) = state.store.list_threads().await else {
                return false;
            };
            let sender_row = threads.iter().find(|t| t.id == sender.thread_id);
            let target_row = threads.iter().find(|t| t.id == target.thread_id);
            match (sender_row, target_row) {
                (Some(s), Some(t)) => {
                    !s.project_id.is_empty() && s.project_id == t.project_id
                        || t.parent_thread_id.as_deref() == Some(sender.thread_id.as_str())
                        || s.parent_thread_id.as_deref() == Some(target.thread_id.as_str())
                }
                _ => false,
            }
        }
        "read" => parent_child || !relay_is_write(action),
        "children" => parent_child,
        _ => match ThreadAccessLevel::parse(&lowered) {
            Ok(ThreadAccessLevel::Full) => true,
            Ok(ThreadAccessLevel::Off) => false,
            Ok(ThreadAccessLevel::Read) => parent_child || !relay_is_write(action),
            Err(_) => false,
        },
    }
}

fn build_relayed_body(
    sender: &SandboxRecord,
    action: RelayAction,
    request_id: &str,
    obj: &Map<String, Value>,
) -> String {
    let mut relayed = Map::new();
    relayed.insert("request_id".to_owned(), json!(request_id));
    relayed.insert("action".to_owned(), json!(action.as_str()));
    if let Some(text) = obj.get("text").and_then(Value::as_str) {
        relayed.insert("text".to_owned(), json!(text));
    }
    if let Some(target_req) = obj.get("target_request_id").and_then(Value::as_str) {
        relayed.insert("target_request_id".to_owned(), json!(target_req));
    }
    if action == RelayAction::Report {
        relayed.insert("child".to_owned(), json!(sender.thread_id));
        for key in ["title", "state", "error", "reply"] {
            if let Some(val) = obj.get(key).and_then(Value::as_str) {
                relayed.insert(key.to_owned(), json!(val));
            }
        }
    }
    Value::Object(relayed).to_string()
}

struct RelayDispatch<'a> {
    sender: &'a SandboxRecord,
    target: &'a SandboxRecord,
    target_session_id: &'a str,
    action: RelayAction,
    relayed_json: &'a str,
    background: bool,
    woke: bool,
    relay_id: Option<u64>,
}

async fn forward_relay(state: &AppState, req: RelayDispatch<'_>) -> (StatusCode, Value) {
    let RelayDispatch {
        sender,
        target,
        target_session_id,
        action,
        relayed_json,
        background,
        woke,
        relay_id,
    } = req;
    let url = format!(
        "{}/v1/sessions/{}/relay",
        target.core_url.trim_end_matches('/'),
        percent_encode_segment(target_session_id)
    );
    let max_retries = if woke {
        state.timings.wake_retry_count
    } else {
        0
    };
    let mut attempt = 0usize;

    let response = loop {
        let mut req = state
            .http
            .post(&url)
            .timeout(state.timings.relay_timeout)
            .bearer_auth(&target.core_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if action == RelayAction::Tell && is_valid_thread_id(&sender.thread_id) {
            req = req.header("x-cloudroom-sender", &sender.thread_id);
        }
        if action == RelayAction::Report && background {
            req = req.header("x-cloudroom-background", "1");
        }
        match req.body(relayed_json.to_owned()).send().await {
            Ok(resp) => break resp,
            Err(err) => {
                if attempt < max_retries && !err.is_timeout() {
                    attempt += 1;
                    let delay_ms =
                        (state.timings.wake_retry_delay.as_millis() as u64 * attempt as u64)
                            .min(500);
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                let (http_status, message) = if err.is_connect() {
                    (StatusCode::SERVICE_UNAVAILABLE, PARENT_BUSY)
                } else {
                    (StatusCode::BAD_GATEWAY, "Could not reach target sandbox.")
                };
                if let Some(id) = relay_id {
                    let _ = state
                        .store
                        .ack_relay(id, RelayDeliveryState::Failed(message.to_owned()))
                        .await;
                }
                return (http_status, json!({ "error": message }));
            }
        }
    };

    let status_code =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let ok = response.status().is_success();
    let raw_body = response.text().await.unwrap_or_default();
    let parsed: Value = serde_json::from_str(&raw_body)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| {
            if ok {
                json!({})
            } else {
                json!({ "error": "Target sandbox returned an invalid response." })
            }
        });

    if let Some(id) = relay_id {
        let delivery = if ok {
            RelayDeliveryState::Delivered
        } else {
            let reason = parsed
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Target sandbox rejected relay.")
                .to_owned();
            RelayDeliveryState::Failed(reason)
        };
        let _ = state.store.ack_relay(id, delivery).await;
    }

    (status_code, parsed)
}

pub(super) async fn handle_relay(
    state: &AppState,
    verified: &VerifiedCoreSandbox,
    payload: &Value,
) -> (StatusCode, Value) {
    let sender = verified.record();
    let Some(obj) = payload.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid relay payload." }),
        );
    };
    let raw_action = obj.get("action").and_then(Value::as_str).unwrap_or("");
    let request_id = obj.get("request_id").and_then(Value::as_str).unwrap_or("");
    if raw_action.is_empty() || request_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Missing action or request_id." }),
        );
    }
    let Ok(action) = RelayAction::parse(raw_action) else {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown relay action." }),
        );
    };

    let target = match resolve_relay_target(state, sender, action, obj).await {
        Ok(RelayTarget::Sandbox(target)) => target,
        Ok(RelayTarget::MissingParent) => {
            return (
                StatusCode::GONE,
                json!({
                    "error": if action == RelayAction::Tell {
                        PARENT_ON_COMPUTER
                    } else {
                        "Not delivered: target thread has no sandbox."
                    }
                }),
            );
        }
        Ok(RelayTarget::MissingTarget) => {
            return (
                StatusCode::GONE,
                json!({ "error": "Not delivered: target thread has no sandbox." }),
            );
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": err }),
            );
        }
    };

    if !relay_access_allowed(state, sender, &target, action).await {
        return (
            StatusCode::FORBIDDEN,
            json!({ "error": "Thread access is disabled in settings." }),
        );
    }

    if !action.is_forwarded() {
        let diag = json!({
            "pinned": true,
            "request_id": request_id,
            "threadId": target.thread_id,
            "receivedAt": now_ms()
        });
        let _ = state
            .store
            .append_diagnostic(&target.store_id, "thread", &diag.to_string())
            .await;
        return (
            StatusCode::OK,
            json!({ "id": target.thread_id, "pinned": true }),
        );
    }

    if target.session.as_deref().is_none_or(str::is_empty) {
        return (StatusCode::CONFLICT, json!({ "error": NO_SESSION }));
    }
    let ready = match activate(state, &target.thread_id, Request::Deliver).await {
        Ok(r) => r,
        Err(error) => return (StatusCode::BAD_GATEWAY, json!({ "error": error })),
    };
    let woke = !matches!(ready.source, WakeSource::Reuse);
    let target = ready.record;
    let Some(target_session_id) = target.session_id().filter(|s| !s.is_empty()) else {
        return (StatusCode::CONFLICT, json!({ "error": NO_SESSION }));
    };

    let relayed_json = build_relayed_body(sender, action, request_id, obj);
    let relay_id = state
        .store
        .enqueue_relay(
            &sender.thread_id,
            &target.thread_id,
            request_id,
            action,
            &relayed_json,
        )
        .await
        .ok()
        .flatten();
    let background = obj.get("background").and_then(Value::as_bool) == Some(true);
    forward_relay(
        state,
        RelayDispatch {
            sender,
            target: &target,
            target_session_id,
            action,
            relayed_json: &relayed_json,
            background,
            woke,
            relay_id,
        },
    )
    .await
}
