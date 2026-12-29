use crate::AppState;
use crate::stdb_client::{MachineLifecycle, SandboxMachineRecord, now_ms};
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::{
    AutoDeletePolicy, ReaperAction, decide_machine_reaper_action,
};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

const RUNNING_THREADS_TIMEOUT: Duration = Duration::from_secs(5);

async fn fetch_busy_machine_hosts(state: &AppState) -> Option<HashSet<String>> {
    let url = format!(
        "{}/api/v1/threads/running",
        state.config.gui_url.trim_end_matches('/')
    );
    for attempt in 0..2 {
        let token = match state.proof_client.acquire(attempt > 0).await {
            Ok(token) => token,
            Err(err) => {
                debug!(error = %err, "machine reaper could not acquire GUI caller proof");
                return None;
            }
        };
        let resp = match state
            .http
            .get(&url)
            .timeout(RUNNING_THREADS_TIMEOUT)
            .header("x-cloudroom-caller", &token)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                debug!(error = %err, "machine reaper could not reach GUI /api/v1/threads/running");
                return None;
            }
        };
        if resp.status() == http::StatusCode::UNAUTHORIZED && attempt == 0 {
            state.proof_client.invalidate(&token).await;
            continue;
        }
        if !resp.status().is_success() {
            debug!(
                status = %resp.status(),
                "machine reaper received non-2xx from GUI /api/v1/threads/running"
            );
            return None;
        }
        let body: Value = match resp.json().await {
            Ok(body) => body,
            Err(err) => {
                debug!(error = %err, "machine reaper failed to parse running threads");
                return None;
            }
        };
        let mut busy = HashSet::new();
        if let Some(items) = body.as_array() {
            for item in items {
                if let Some(host_id) = item
                    .get("hostId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    busy.insert(host_id.to_owned());
                }
            }
        }
        return Some(busy);
    }
    None
}

async fn try_suspend_machine(state: &AppState, rec: &SandboxMachineRecord) -> bool {
    if let Err(err) = state.driver.stop(&rec.sandbox_name, false).await {
        warn!(
            launch_key = %rec.launch_key,
            sandbox = %rec.sandbox_name,
            error = %err,
            "reaper failed to suspend idle sandbox machine"
        );
        return false;
    }
    if let Err(err) = state
        .store
        .update_sandbox_machine_state(&rec.launch_key, MachineLifecycle::Suspended)
        .await
    {
        warn!(
            launch_key = %rec.launch_key,
            error = %err,
            "reaper failed to persist suspended machine state"
        );
    }
    true
}

async fn try_delete_machine(state: &AppState, rec: &SandboxMachineRecord) -> bool {
    let _ = state
        .store
        .set_sandbox_machine_grant(&rec.launch_key, rec.host_id.clone(), None)
        .await;
    if let Err(err) = state.driver.delete(&rec.sandbox_name).await {
        warn!(
            launch_key = %rec.launch_key,
            sandbox = %rec.sandbox_name,
            error = %err,
            "reaper failed to delete expired sandbox machine"
        );
        return false;
    }
    if let Err(err) = state.store.delete_sandbox_machine(&rec.launch_key).await {
        warn!(
            launch_key = %rec.launch_key,
            error = %err,
            "reaper failed to delete sandbox machine row"
        );
        return false;
    }
    state
        .forget_machine_activity(&rec.launch_key, rec.host_id.as_deref())
        .await;
    true
}

async fn sweep_orphaned_machine_containers(state: &AppState) -> usize {
    let Ok(containers) = state.driver.list(Some("room-mach-")).await else {
        return 0;
    };
    if containers.is_empty() {
        return 0;
    }
    let Ok(records) = state.store.list_sandbox_machines().await else {
        return 0;
    };
    let tracked: HashSet<&str> = records
        .iter()
        .map(|rec| rec.sandbox_name.as_str())
        .collect();
    let mut deleted = 0usize;
    for container in containers {
        if tracked.contains(container.name.as_str()) {
            continue;
        }
        if let Err(err) = state.driver.delete(&container.name).await {
            warn!(
                sandbox = %container.name,
                error = %err,
                "reaper failed to remove orphaned machine container"
            );
        } else {
            deleted += 1;
            info!(
                sandbox = %container.name,
                "reaper removed orphaned sandbox machine container"
            );
        }
    }
    deleted
}

pub async fn reap_machines_once(
    state: &AppState,
    idle_sleep_ms: Option<i64>,
    auto_delete: AutoDeletePolicy,
) -> (usize, usize) {
    let machines = match state.store.list_sandbox_machines().await {
        Ok(list) => list,
        Err(err) => {
            warn!(error = %err, "reaper failed to list sandbox machines");
            return (0, 0);
        }
    };

    let mut busy_hosts: Option<Option<HashSet<String>>> = None;
    let now = now_ms();
    let mut slept = 0usize;
    let mut deleted = 0usize;

    for rec in machines {
        let lock = {
            let mut map = state.wake_locks.lock().await;
            map.entry(format!("machine:{}", rec.launch_key))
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
        let last_active = state
            .last_machine_activity(&rec.launch_key, rec.host_id.as_deref())
            .await
            .map_or(rec.updated_at_ms, |ts| ts.max(rec.updated_at_ms));
        let idle_ms = now.saturating_sub(last_active);

        let action = decide_machine_reaper_action(
            rec.lifecycle,
            status == SandboxState::Running,
            idle_ms,
            idle_sleep_ms,
            auto_delete,
        );
        if action == ReaperAction::Keep {
            continue;
        }

        if status == SandboxState::Running
            && let Some(host_id) = rec.host_id.as_deref()
        {
            let hosts = match &busy_hosts {
                Some(cached) => cached.as_ref(),
                None => {
                    let loaded = fetch_busy_machine_hosts(state).await;
                    busy_hosts.insert(loaded).as_ref()
                }
            };
            match hosts {
                None => continue,
                Some(set) if set.contains(host_id) => {
                    state.touch_machine_activity(host_id).await;
                    continue;
                }
                Some(_) => {}
            }
        }

        match action {
            ReaperAction::Keep => {}
            ReaperAction::Sleep => {
                if try_suspend_machine(state, &rec).await {
                    slept += 1;
                }
            }
            ReaperAction::Delete => {
                if try_delete_machine(state, &rec).await {
                    deleted += 1;
                }
            }
        }
    }

    deleted += sweep_orphaned_machine_containers(state).await;
    (slept, deleted)
}

pub async fn enforce_max_running_machines(state: &AppState, exclude_key: &str) {
    let max_running = state.config.sandbox_max_running;
    if max_running == 0 {
        return;
    }

    let Ok(machines) = state.store.list_sandbox_machines().await else {
        return;
    };
    let core_running = match state.driver.list(None).await {
        Ok(list) => list
            .into_iter()
            .filter(|item| {
                item.status == SandboxState::Running && !item.name.starts_with("room-mach-")
            })
            .count(),
        Err(_) => 0,
    };

    let mut running: Vec<(i64, SandboxMachineRecord)> = Vec::new();
    for rec in machines {
        if rec.launch_key == exclude_key {
            continue;
        }
        if state
            .driver
            .status(&rec.sandbox_name)
            .await
            .unwrap_or(SandboxState::Missing)
            == SandboxState::Running
        {
            let last_active = state
                .last_machine_activity(&rec.launch_key, rec.host_id.as_deref())
                .await
                .map_or(rec.updated_at_ms, |ts| ts.max(rec.updated_at_ms));
            running.push((last_active, rec));
        }
    }

    let mut total_running = core_running + running.len();
    if total_running < max_running {
        return;
    }

    let busy_hosts = fetch_busy_machine_hosts(state).await;
    running.sort_by_key(|(last_active, _)| *last_active);
    for (_, victim) in running {
        if total_running < max_running {
            break;
        }
        if let Some(host_id) = victim.host_id.as_deref() {
            match &busy_hosts {
                None => continue,
                Some(set) if set.contains(host_id) => continue,
                Some(_) => {}
            }
        }
        let lock = {
            let mut map = state.wake_locks.lock().await;
            map.entry(format!("machine:{}", victim.launch_key))
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };
        if try_suspend_machine(state, &victim).await {
            total_running = total_running.saturating_sub(1);
            info!(
                evicted_machine = %victim.launch_key,
                max_running,
                "LRU-suspended idle sandbox machine to satisfy max_running cap"
            );
        }
    }
}
