//! One booted, unassigned sandbox per bridge. Thread mappings remain in SpacetimeDB.
use crate::AppState;
use cloudroom_lxc_driver::{CreateSandboxOptions, ExecOptions, SandboxBootstrap, SandboxState};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

const PREFIX: &str = "room-spare-";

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

async fn clean_unassigned(state: &AppState) -> Result<(), String> {
    let assigned: BTreeSet<_> = state.store.list_sandboxes().await.map_err(|e| e.to_string())?
        .into_iter().map(|record| record.sandbox_name).collect();
    for instance in state.driver.list(Some(PREFIX)).await.map_err(|e| e.to_string())? {
        // Only this bridge's reserved, UUID-shaped names belong to the spare worker.
        let owned = instance.name.strip_prefix(PREFIX)
            .is_some_and(|suffix| suffix.len() == 32 && Uuid::parse_str(suffix).is_ok());
        if owned && !assigned.contains(&instance.name) {
            state.driver.delete(&instance.name).await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

async fn refill(state: &AppState) -> Result<(), String> {
    let mut slot = state.spare.lock().await;
    let path = state.config.template_state_path.clone();
    let _template_lock = tokio::task::spawn_blocking(move || {
        crate::state_cli::lock_template_directory(&path, false)
    }).await.map_err(|e| e.to_string())??;
    let Some(registry) = crate::state_cli::read_template_state(&state.config.template_state_path)? else {
        return Ok(());
    };
    let cloudroom_selfhost_protocol::update::TemplateSlot::Managed { generation } = registry.pointer.active() else {
        return Ok(());
    };
    let template = generation.name.as_str().to_owned();
    if let Some(spare) = slot.as_ref() {
        let power = state.driver.status(&spare.name).await.map_err(|e| e.to_string())?;
        if spare.template == template && power == SandboxState::Running {
            return Ok(());
        }
        state.driver.delete(&spare.name).await.map_err(|e| e.to_string())?;
        slot.take();
    }
    let used_ports: Vec<_> = state.store.list_sandboxes().await.map_err(|e| e.to_string())?
        .into_iter().map(|record| record.core_port.get()).collect();
    let port = state.driver.allocate_port(&used_ports).await.map_err(|e| e.to_string())?;
    let name = format!("{PREFIX}{}", Uuid::new_v4().simple());
    state.driver.create(&name, clone_options(state, template.clone(), port, SandboxBootstrap::Spare, false, BTreeMap::new()))
        .await.map_err(|e| e.to_string())?;

    // A booted container can accept lxc exec before its system manager is ready.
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
        loop {
            match clean_unassigned(&state).await {
                Ok(()) => break,
                Err(error) => tracing::warn!(%error, "could not reconcile sandbox spares"),
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = shutdown.changed() => return,
            }
        }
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
                // Refills are retried by the next timer or composer request.
            }
        }
        if let Some(spare) = state.spare.lock().await.take()
            && let Err(error) = state.driver.delete(&spare.name).await
        {
            tracing::warn!(%error, "could not clean up sandbox spare");
        }
    })
}
