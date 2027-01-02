use crate::AppState;
use cloudroom_host_state::{lock_template_directory, read_template_state};
use cloudroom_lxc_driver::{CreateSandboxOptions, ExecOptions, SandboxBootstrap, SandboxState};
use cloudroom_selfhost_protocol::constants::SPARE_PREFIX as PREFIX;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

pub struct Spare {
    pub name: String,
    pub template: String,
    pub port: u16,
}

pub(crate) fn clone_options(
    state: &AppState,
    template: String,
    port: u16,
    bootstrap: SandboxBootstrap,
    attach_gpu: bool,
    labels: BTreeMap<String, String>,
) -> CreateSandboxOptions {
    let config = &state.config;
    CreateSandboxOptions {
        template,
        core_port: port,
        callback_port: Some(config.listen_port),
        bootstrap,
        profiles: config.sandbox_profiles.clone(),
        memory_limit: Some(config.sandbox_memory_limit.clone()),
        cpu_limit: Some(config.sandbox_cpu_limit.clone()),
        pids_limit: Some(config.sandbox_pids_limit.clone()),
        attach_gpu,
        storage_pool: config.storage_pool.clone(),
        labels,
    }
}

pub(crate) fn take(state: &AppState, template: &str) -> Option<Spare> {
    let mut slot = state.spare.try_lock().ok()?;
    if slot.as_ref()?.template != template {
        state.refill_spare.notify_one();
        return None;
    }
    let spare = slot.take();
    state.refill_spare.notify_one();
    spare
}

async fn assigned_names(state: &AppState) -> Result<BTreeSet<String>, String> {
    Ok(state
        .store
        .list_sandboxes()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|rec| rec.sandbox_name)
        .collect())
}

async fn clean_unassigned(state: &AppState, active: Option<&Spare>) -> Result<(), String> {
    let instances = state
        .driver
        .list(Some(PREFIX))
        .await
        .map_err(|e| e.to_string())?;
    let assigned = assigned_names(state).await?;
    let candidates: Vec<_> = instances
        .into_iter()
        .map(|instance| instance.name)
        .filter(|name| {
            name.strip_prefix(PREFIX).is_some_and(|suffix| {
                suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) && active.is_none_or(|spare| spare.name != *name)
                && !assigned.contains(name)
        })
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }

    let pending_wakes: Vec<_> = state
        .wake_locks
        .lock()
        .await
        .values()
        .filter(|lock| lock.try_lock().is_err())
        .cloned()
        .collect();
    for lock in pending_wakes {
        let _guard = lock.lock().await;
    }

    let assigned = assigned_names(state).await?;
    let mut failure = Ok(());
    for name in candidates {
        if !assigned.contains(&name)
            && let Err(error) = state.driver.delete(&name).await
        {
            tracing::warn!(sandbox = %name, %error, "could not delete unassigned sandbox spare");
            failure = Err(error.to_string());
        }
    }
    failure
}

async fn refill(state: &AppState) -> Result<(), String> {
    let mut slot = state.spare.lock().await;
    clean_unassigned(state, slot.as_ref()).await?;
    let path = state.config.template_state_path.clone();
    let _template_lock = tokio::task::spawn_blocking(move || {
        lock_template_directory(&path, false)
    })
    .await
    .map_err(|e| e.to_string())??;
    let Some(registry) = read_template_state(&state.config.template_state_path)?
    else {
        return Ok(());
    };
    let template = registry.pointer.active().name.as_str().to_owned();
    if let Some(spare) = slot.as_ref() {
        let power = state
            .driver
            .status(&spare.name)
            .await
            .map_err(|e| e.to_string())?;
        if spare.template == template && power == SandboxState::Running {
            return Ok(());
        }
    }
    if let Some(stale) = slot.take() {
        state
            .driver
            .delete(&stale.name)
            .await
            .map_err(|e| e.to_string())?;
    }
    let used_ports: Vec<_> = state.store.list_sandboxes().await.map_err(|e| e.to_string())?
        .into_iter().map(|record| record.core_port.get()).collect();
    let port = state.driver.allocate_port(&used_ports).await.map_err(|e| e.to_string())?;
    let name = format!("{PREFIX}{}", Uuid::new_v4().simple());
    state.driver.create(&name, clone_options(state, template.clone(), port, SandboxBootstrap::Spare, false, BTreeMap::new()))
        .await.map_err(|e| e.to_string())?;

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = state.driver.exec(&name, vec![
            "systemctl".into(), "show".into(), "cloudroom.service".into(),
            "-p".into(), "ActiveState".into(), "--value".into(),
        ], ExecOptions { timeout_ms: Some(1_000), ..ExecOptions::default() }).await;
        if status.is_ok_and(|result| result.exit_code() == Some(0) && result.stdout().trim() == "inactive") {
            *slot = Some(Spare { name, template, port });
            return Ok(());
        }
        if Instant::now() >= deadline {
            state.driver.delete(&name).await.map_err(|e| e.to_string())?;
            return Err("The spare sandbox did not boot with Core inactive".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub fn spawn_worker(state: Arc<AppState>, mut shutdown: watch::Receiver<bool>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut refresh = tokio::time::interval(Duration::from_secs(30));
        refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = refresh.tick() => {}
                _ = state.refill_spare.notified() => {}
                _ = shutdown.changed() => break,
            }
            if let Err(error) = refill(&state).await {
                tracing::warn!(%error, "could not prepare sandbox spare");
            }
        }
        if let Some(spare) = state.spare.lock().await.take()
            && let Err(error) = state.driver.delete(&spare.name).await
        {
            tracing::warn!(%error, "could not clean up sandbox spare");
        }
    })
}
