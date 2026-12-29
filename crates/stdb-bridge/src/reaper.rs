use crate::AppState;
use crate::stdb_client::{SandboxRecord, now_ms};
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::{
    AutoDeletePolicy, DrainOutcome, ReaperAction, SandboxLifecycle, decide_reaper_action,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

pub fn spawn_reaper_worker(
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let interval = Duration::from_secs(state.config.sandbox_reaper_interval_secs.max(10));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let (slept, deleted) = reap_sandboxes_once(&state).await;
                    if slept > 0 || deleted > 0 {
                        info!(slept, deleted, "sandbox reaper cycle complete");
                    }
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        debug!("sandbox reaper worker stopping");
                        break;
                    }
                }
            }
        }
    })
}

async fn load_auto_delete_policy(state: &AppState) -> AutoDeletePolicy {
    let Ok(Some(raw)) = state.store.get_config("settings").await else {
        return AutoDeletePolicy::Never;
    };
    serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("autoDeleteDays").cloned())
        .and_then(|v| AutoDeletePolicy::from_json(&v).ok())
        .unwrap_or(AutoDeletePolicy::Never)
}

/// Calls Core `POST /v1/drain {"hold": true}` before stopping a running sandbox.
/// Distinguishes `Drained` (history flushed), `Busy` (active turn/report), and `Unreachable`.
async fn drain_before_stop(state: &AppState, rec: &SandboxRecord) -> DrainOutcome {
    let url = format!("{}/v1/drain", rec.core_url.trim_end_matches('/'));
    let resp = state
        .http
        .post(&url)
        .timeout(DRAIN_TIMEOUT)
        .bearer_auth(&rec.core_token)
        .json(&json!({ "hold": true }))
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            let body: Value = r.json().await.unwrap_or(Value::Null);
            if body.get("drained").and_then(Value::as_bool).unwrap_or(true) {
                DrainOutcome::Drained
            } else {
                DrainOutcome::Busy
            }
        }
        Ok(r) => {
            let reason = format!("http {}", r.status());
            debug!(
                thread = %rec.thread_id,
                reason = %reason,
                "core /v1/drain returned non-2xx; treating as stoppable"
            );
            DrainOutcome::Unreachable { reason }
        }
        Err(err) => {
            let reason = err.to_string();
            debug!(
                thread = %rec.thread_id,
                error = %reason,
                "core /v1/drain unreachable; treating as stoppable"
            );
            DrainOutcome::Unreachable { reason }
        }
    }
}

async fn try_sleep_sandbox(state: &AppState, rec: &SandboxRecord) -> bool {
    if !drain_before_stop(state, rec).await.is_stoppable() {
        // Active turn/report: bump updated_at_ms so the next cycle respects real activity.
        let mut refreshed = rec.clone();
        refreshed.updated_at_ms = now_ms();
        let _ = state.store.upsert_sandbox(refreshed).await;
        return false;
    }

    if let Err(err) = state.driver.stop(&rec.sandbox_name, false).await {
        warn!(
            thread = %rec.thread_id,
            sandbox = %rec.sandbox_name,
            error = %err,
            "reaper failed to stop idle sandbox"
        );
        return false;
    }

    let next_desired = rec.desired_state.after_idle_sleep();
    let next_lifecycle = SandboxLifecycle::Stopped(rec.session_id().map(ToOwned::to_owned));
    if let Err(err) = state
        .store
        .update_sandbox_state(&rec.thread_id, next_desired, next_lifecycle)
        .await
    {
        warn!(thread = %rec.thread_id, error = %err, "reaper failed to persist stopped state");
    }
    true
}

async fn try_delete_sandbox(state: &AppState, rec: &SandboxRecord, status: SandboxState) -> bool {
    if status == SandboxState::Running {
        if !drain_before_stop(state, rec).await.is_stoppable() {
            let mut refreshed = rec.clone();
            refreshed.updated_at_ms = now_ms();
            let _ = state.store.upsert_sandbox(refreshed).await;
            return false;
        }
        if let Err(err) = state.driver.stop(&rec.sandbox_name, true).await {
            warn!(
                thread = %rec.thread_id,
                sandbox = %rec.sandbox_name,
                error = %err,
                "reaper failed to stop expired sandbox"
            );
            return false;
        }
    }

    if status != SandboxState::Missing
        && let Err(err) = state.driver.delete(&rec.sandbox_name).await
    {
        warn!(
            thread = %rec.thread_id,
            sandbox = %rec.sandbox_name,
            error = %err,
            "reaper failed to delete expired sandbox"
        );
        return false;
    }

    if let Err(err) = state.store.delete_sandbox(&rec.thread_id).await {
        warn!(thread = %rec.thread_id, error = %err, "reaper failed to delete sandbox row");
        return false;
    }
    true
}

pub async fn reap_sandboxes_once(state: &AppState) -> (usize, usize) {
    let auto_delete = load_auto_delete_policy(state).await;
    let idle_sleep_ms = (state.config.sandbox_idle_sleep_secs > 0)
        .then(|| (state.config.sandbox_idle_sleep_secs as i64).saturating_mul(1_000));

    if idle_sleep_ms.is_none() && auto_delete == AutoDeletePolicy::Never {
        return (0, 0);
    }

    let sandboxes = match state.store.list_sandboxes().await {
        Ok(list) => list,
        Err(err) => {
            warn!(error = %err, "reaper failed to list sandboxes");
            return (0, 0);
        }
    };

    let now = now_ms();
    let mut slept = 0usize;
    let mut deleted = 0usize;

    for rec in sandboxes {
        let lock = {
            let mut map = state.wake_locks.lock().await;
            map.entry(rec.thread_id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };

        let status = state
            .driver
            .status(&rec.sandbox_name)
            .await
            .unwrap_or(SandboxState::Missing);
        let idle_ms = now.saturating_sub(rec.updated_at_ms);

        match decide_reaper_action(
            rec.desired_state,
            status == SandboxState::Running,
            idle_ms,
            idle_sleep_ms,
            auto_delete,
        ) {
            ReaperAction::Keep => {}
            ReaperAction::Sleep => {
                if try_sleep_sandbox(state, &rec).await {
                    slept += 1;
                }
            }
            ReaperAction::Delete => {
                if try_delete_sandbox(state, &rec, status).await {
                    deleted += 1;
                }
            }
        }
    }

    (slept, deleted)
}

/// LRU backpressure: before waking `exclude_thread`, sleeps the oldest idle running sandboxes
/// until fewer than `sandbox_max_running` remain running.
pub async fn enforce_max_running(state: &AppState, exclude_thread: &str) {
    let max_running = state.config.sandbox_max_running;
    if max_running == 0 {
        return;
    }

    let Ok(sandboxes) = state.store.list_sandboxes().await else {
        return;
    };

    let mut running: Vec<SandboxRecord> = Vec::new();
    for rec in sandboxes {
        if rec.thread_id == exclude_thread {
            continue;
        }
        if state
            .driver
            .status(&rec.sandbox_name)
            .await
            .unwrap_or(SandboxState::Missing)
            == SandboxState::Running
        {
            running.push(rec);
        }
    }

    if running.len() < max_running {
        return;
    }

    running.sort_by_key(|r| r.updated_at_ms);
    let mut remaining = running.len();
    for victim in running {
        if remaining < max_running {
            break;
        }
        let lock = {
            let mut map = state.wake_locks.lock().await;
            map.entry(victim.thread_id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };
        if try_sleep_sandbox(state, &victim).await {
            remaining -= 1;
            info!(
                evicted_thread = %victim.thread_id,
                max_running,
                "LRU-slept idle sandbox to satisfy max_running cap"
            );
        }
    }
}
