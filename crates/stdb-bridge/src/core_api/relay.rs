use super::{is_valid_thread_id, percent_encode_segment};
use crate::AppState;
use crate::auth::VerifiedCoreSandbox;
use crate::stdb_client::{SandboxRecord, StoreError, now_ms};
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::{
    DesiredSandboxState, RelayAction, RelayDeliveryState, SandboxLifecycle, ThreadAccessLevel,
};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::time::Duration;

pub const PARENT_ON_COMPUTER: &str = "Not delivered: your parent runs on the user's computer, which this message can't reach. It still gets your reply when this turn ends.";
pub const PARENT_BUSY: &str =
    "The other thread's Cloudroom is busy or updating. Try again shortly.";
pub const NO_SESSION: &str =
    "It has no agent session yet: its setup is still running, or it failed.";

enum RelayTarget {
    Sandbox {
        record: Box<SandboxRecord>,
        is_parent: bool,
    },
    MissingParent,
    MissingTarget,
}

async fn resolve_relay_target(
    state: &AppState,
    sender: &SandboxRecord,
    action: RelayAction,
    obj: &Map<String, Value>,
) -> Result<RelayTarget, StoreError> {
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

    match state.store.get_sandbox(target_thread_id).await? {
        Some(record) => Ok(RelayTarget::Sandbox {
            record: Box::new(record),
            is_parent,
        }),
        None => Ok(if is_parent {
            RelayTarget::MissingParent
        } else {
            RelayTarget::MissingTarget
        }),
    }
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
    target: &SandboxRecord,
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

    let (target, is_parent) = match resolve_relay_target(state, sender, action, obj).await {
        Ok(RelayTarget::Sandbox { record, is_parent }) => (*record, is_parent),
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
                json!({ "error": err.to_string() }),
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

    let Some(target_session_id) = target.session_id().filter(|s| !s.is_empty()) else {
        return (StatusCode::CONFLICT, json!({ "error": NO_SESSION }));
    };

    let status = state
        .driver
        .status(&target.sandbox_name)
        .await
        .unwrap_or(SandboxState::Missing);
    if status == SandboxState::Missing {
        return (
            StatusCode::GONE,
            json!({
                "error": if is_parent && action == RelayAction::Tell {
                    PARENT_ON_COMPUTER
                } else {
                    "Not delivered: target sandbox is missing."
                }
            }),
        );
    }

    let mut woke = false;
    if status == SandboxState::Stopped {
        if let Err(err) = state.driver.start(&target.sandbox_name).await {
            return (
                StatusCode::BAD_GATEWAY,
                json!({ "error": format!("Could not wake target sandbox: {err}") }),
            );
        }
        let _ = state
            .store
            .update_sandbox_state(
                &target.thread_id,
                DesiredSandboxState::Running,
                SandboxLifecycle::Running(Some(target_session_id.to_owned())),
            )
            .await;
        woke = true;
    }

    let is_report = action == RelayAction::Report;
    let mut relayed = Map::new();
    relayed.insert("request_id".to_owned(), json!(request_id));
    relayed.insert("action".to_owned(), json!(action.as_str()));
    if let Some(text) = obj.get("text").and_then(Value::as_str) {
        relayed.insert("text".to_owned(), json!(text));
    }
    if let Some(target_req) = obj.get("target_request_id").and_then(Value::as_str) {
        relayed.insert("target_request_id".to_owned(), json!(target_req));
    }
    if is_report {
        relayed.insert("child".to_owned(), json!(sender.thread_id));
        for key in ["title", "state", "error", "reply"] {
            if let Some(val) = obj.get(key).and_then(Value::as_str) {
                relayed.insert(key.to_owned(), json!(val));
            }
        }
    }

    let relayed_json = Value::Object(relayed).to_string();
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

    let url = format!(
        "{}/v1/sessions/{}/relay",
        target.core_url.trim_end_matches('/'),
        percent_encode_segment(target_session_id)
    );
    let max_retries = if woke { state.wake_retry_count } else { 0 };
    let mut attempt = 0usize;

    let response = loop {
        let mut req = state
            .http
            .post(&url)
            .timeout(state.relay_timeout)
            .bearer_auth(&target.core_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if action == RelayAction::Tell && is_valid_thread_id(&sender.thread_id) {
            req = req.header("x-cloudroom-sender", &sender.thread_id);
        }
        if is_report && obj.get("background").and_then(Value::as_bool) == Some(true) {
            req = req.header("x-cloudroom-background", "1");
        }
        match req.body(relayed_json.clone()).send().await {
            Ok(resp) => break resp,
            Err(err) => {
                if attempt < max_retries && !err.is_timeout() {
                    attempt += 1;
                    let delay_ms =
                        (state.wake_retry_delay.as_millis() as u64 * attempt as u64).min(500);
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
