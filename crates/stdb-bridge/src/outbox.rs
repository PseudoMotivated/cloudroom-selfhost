use crate::AppState;
use crate::activation::{Request, WakeSource, activate};
use crate::stdb_client::{LoopOutboxItem, LoopRecord, SandboxRecord};
use cloudroom_selfhost_protocol::{
    DispatchedLoopRun, LoopKind, LoopMode, LoopRunState, is_one_shot_loop, percent_encode_segment,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

pub fn spawn_outbox_worker(
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(DEFAULT_POLL_INTERVAL);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let count = process_outbox_once(&state).await;
                    if count > 0 {
                        debug!(processed = count, "processed loop_run_outbox entries");
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        debug!("loop_run_outbox worker stopping");
                        break;
                    }
                }
            }
        }
    })
}

pub async fn process_outbox_once(state: &AppState) -> usize {
    let pending = match state.store.list_pending_loop_runs().await {
        Ok(items) => items,
        Err(err) => {
            warn!(error = %err, "failed to poll loop_run_outbox");
            return 0;
        }
    };

    let mut processed = 0usize;
    for item in pending {
        dispatch_outbox_item(state, &item).await;
        processed += 1;
    }
    processed
}

struct OutboxDispatch<'a> {
    item: &'a LoopOutboxItem,
    loop_rec: &'a LoopRecord,
    sandbox: &'a SandboxRecord,
    session_id: &'a str,
    prompt_text: &'a str,
    is_wake: bool,
    woke: bool,
}

async fn post_outbox_relay(state: &AppState, dispatch: OutboxDispatch<'_>) {
    let OutboxDispatch {
        item,
        loop_rec,
        sandbox,
        session_id,
        prompt_text,
        is_wake,
        woke,
    } = dispatch;
    let request_id = format!("loop_{}", item.id);
    let url = format!(
        "{}/v1/sessions/{}/relay",
        sandbox.core_url.trim_end_matches('/'),
        percent_encode_segment(session_id)
    );
    let trimmed = prompt_text.trim();
    let text = if is_wake {
        format!("[Wake: {}]\n{trimmed}", loop_rec.name)
    } else {
        trimmed.to_owned()
    };
    let body = json!({
        "request_id": request_id,
        "action": "tell",
        "text": text
    });

    let max_attempts = if woke {
        state.timings.wake_retry_count.max(1)
    } else {
        1
    };

    for attempt in 0..max_attempts {
        match state
            .http
            .post(&url)
            .timeout(state.timings.relay_timeout)
            .bearer_auth(&sandbox.core_token)
            .json(&body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let _ = state
                    .store
                    .ack_loop_run(
                        item.id,
                        LoopRunState::Dispatched(DispatchedLoopRun {
                            request_id: request_id.clone(),
                            woke_sandbox: woke,
                        }),
                    )
                    .await;
                return;
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                if woke && attempt + 1 < max_attempts && matches!(code, 502..=504) {
                    tokio::time::sleep(state.timings.wake_retry_delay).await;
                    continue;
                }
                let reason = if text.trim().is_empty() {
                    format!("http_{code}")
                } else {
                    format!("http_{code}: {text}")
                };
                let _ = state
                    .store
                    .ack_loop_run(item.id, LoopRunState::Failed(reason))
                    .await;
                return;
            }
            Err(_) if attempt + 1 < max_attempts => {
                tokio::time::sleep(state.timings.wake_retry_delay).await;
            }
            Err(err) => {
                let _ = state
                    .store
                    .ack_loop_run(item.id, LoopRunState::Failed(err.to_string()))
                    .await;
                return;
            }
        }
    }
}

async fn dispatch_outbox_item(state: &AppState, item: &LoopOutboxItem) {
    let loop_rec = match state.store.get_loop(&item.loop_id).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            let _ = state
                .store
                .ack_loop_run(item.id, LoopRunState::Skipped("loop_missing".to_owned()))
                .await;
            return;
        }
        Err(err) => {
            warn!(outbox_id = item.id, error = %err, "failed to load loop for outbox entry");
            return;
        }
    };

    if matches!(loop_rec.mode, LoopMode::Paused(_)) {
        let _ = state
            .store
            .ack_loop_run(item.id, LoopRunState::Skipped("loop_paused".to_owned()))
            .await;
        return;
    }

    let outbox_payload: Value = serde_json::from_str(&item.payload_json).unwrap_or(Value::Null);
    let thread_id = outbox_payload
        .get("thread_id")
        .and_then(Value::as_str)
        .or_else(|| loop_rec.payload.get("thread_id").and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    let prompt = outbox_payload
        .get("prompt")
        .and_then(Value::as_str)
        .or_else(|| loop_rec.payload.get("prompt").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty());
    let schedule_json = Value::Object(loop_rec.schedule.clone()).to_string();
    let payload_json = Value::Object(loop_rec.payload.clone()).to_string();
    let is_wake = LoopKind::from_opt_str(loop_rec.payload.get("kind").and_then(Value::as_str))
        == LoopKind::Wake
        || is_one_shot_loop(&schedule_json, &payload_json);
    if loop_rec
        .payload
        .get("new_thread")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        debug!(outbox_id = item.id, loop_id = %item.loop_id, "new_thread loop relayed to target thread session");
    }

    let Some(thread_id) = thread_id else {
        let _ = state
            .store
            .ack_loop_run(item.id, LoopRunState::Skipped("no_target_thread".to_owned()))
            .await;
        return;
    };

    let Some(prompt_text) = prompt else {
        let _ = state
            .store
            .ack_loop_run(
                item.id,
                LoopRunState::Skipped("missing_session_or_prompt".to_owned()),
            )
            .await;
        return;
    };

    let ready = match activate(state, thread_id, Request::Deliver).await {
        Ok(r) => r,
        Err(error) => {
            let _ = state
                .store
                .ack_loop_run(item.id, LoopRunState::Failed(error))
                .await;
            return;
        }
    };
    let woke = !matches!(ready.source, WakeSource::Reuse);
    let sandbox = ready.record;

    let Some(session_id) = sandbox.session_id().filter(|s| !s.is_empty()) else {
        let _ = state
            .store
            .ack_loop_run(
                item.id,
                LoopRunState::Skipped("missing_session_or_prompt".to_owned()),
            )
            .await;
        return;
    };

    post_outbox_relay(
        state,
        OutboxDispatch {
            item,
            loop_rec: &loop_rec,
            sandbox: &sandbox,
            session_id,
            prompt_text,
            is_wake,
            woke,
        },
    )
    .await;
}
