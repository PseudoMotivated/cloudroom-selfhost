mod machines;

pub use self::machines::{enforce_max_running_machines, reap_machines_once};

use crate::AppState;
use crate::stdb_client::{SandboxMachineRecord, SandboxRecord};
use cloudroom_host_state::now_ms;
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::{
    AutoDeletePolicy, DrainOutcome, ReaperAction, SandboxLifecycle, decide_reaper_action,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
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
    if let Err(error) = state.store.remember(rec).await {
        tracing::error!(%error, "cannot retain thread policy");
        return false;
    }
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

    let mut slept = 0usize;
    let mut deleted = 0usize;

    if idle_sleep_ms.is_some() || auto_delete != AutoDeletePolicy::Never {
        let sandboxes = match state.store.list_sandboxes().await {
            Ok(list) => list,
            Err(err) => {
                warn!(error = %err, "reaper failed to list sandboxes");
                Vec::new()
            }
        };

        let now = now_ms();
        for rec in sandboxes {
            let lock = wake_lock(state, rec.thread_id.clone()).await;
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
    }

    let (mach_slept, mach_deleted) = reap_machines_once(state, idle_sleep_ms, auto_delete).await;
    state
        .wake_locks
        .lock()
        .await
        .retain(|_, lock| Arc::strong_count(lock) > 1 || lock.try_lock().is_err());
    (slept + mach_slept, deleted + mach_deleted)
}

async fn wake_lock(state: &AppState, key: String) -> Arc<Mutex<()>> {
    let mut map = state.wake_locks.lock().await;
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

enum WakeTarget<'a> {
    Core(&'a str),
    Machine(&'a str),
}

struct RunningSandboxes {
    core: Vec<SandboxRecord>,
    machines: Vec<SandboxMachineRecord>,
}

impl RunningSandboxes {
    async fn load(state: &AppState) -> Result<Self, String> {
        let core = state
            .store
            .list_sandboxes()
            .await
            .map_err(|e| e.to_string())?;
        let machines = state
            .store
            .list_sandbox_machines()
            .await
            .map_err(|e| e.to_string())?;
        let running: HashSet<_> = state
            .driver
            .list(None)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|instance| instance.status == SandboxState::Running)
            .map(|instance| instance.name)
            .collect();

        Ok(Self {
            core: core
                .into_iter()
                .filter(|rec| running.contains(&rec.sandbox_name))
                .collect(),
            machines: machines
                .into_iter()
                .filter(|rec| running.contains(&rec.sandbox_name))
                .collect(),
        })
    }
}

pub async fn enforce_max_running(state: &AppState, exclude_thread: &str) {
    enforce_running_limit(state, WakeTarget::Core(exclude_thread)).await;
}

async fn enforce_running_limit(state: &AppState, target: WakeTarget<'_>) {
    let max_running = state.config.sandbox_max_running;
    if max_running == 0 {
        return;
    }

    let RunningSandboxes {
        mut core,
        mut machines,
    } = match RunningSandboxes::load(state).await {
        Ok(running) => running,
        Err(error) => {
            warn!(%error, "reaper could not count running sandboxes and machines");
            return;
        }
    };
    let mut remaining = core.len() + machines.len();
    if remaining < max_running {
        return;
    }

    match target {
        WakeTarget::Core(thread) => {
            core.retain(|rec| rec.thread_id != thread);
            evict_core(state, core, &mut remaining).await;
            machines::evict_machines(state, machines, &mut remaining).await;
        }
        WakeTarget::Machine(key) => {
            machines.retain(|rec| rec.launch_key != key);
            machines::evict_machines(state, machines, &mut remaining).await;
            evict_core(state, core, &mut remaining).await;
        }
    }
}

async fn evict_core(state: &AppState, mut running: Vec<SandboxRecord>, remaining: &mut usize) {
    let max_running = state.config.sandbox_max_running;
    running.sort_by_key(|rec| rec.updated_at_ms);
    for victim in running {
        if *remaining < max_running {
            break;
        }
        let lock = wake_lock(state, victim.thread_id.clone()).await;
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };
        let Ok(Some(current)) = state.store.get_sandbox(&victim.thread_id).await else {
            continue;
        };
        if current.sandbox_name != victim.sandbox_name
            || current.updated_at_ms != victim.updated_at_ms
            || !matches!(
                state.driver.status(&current.sandbox_name).await,
                Ok(SandboxState::Running)
            )
        {
            continue;
        }
        if try_sleep_sandbox(state, &current).await {
            *remaining -= 1;
            info!(
                evicted_thread = %current.thread_id,
                max_running,
                "LRU-slept idle sandbox to satisfy max_running cap"
            );
        }
    }
}
