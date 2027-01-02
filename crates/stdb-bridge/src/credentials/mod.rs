mod antigravity;
mod codex;
mod files;
mod github;
mod install;
mod logins;

pub(crate) use antigravity::{AgyLoginRun, handle_antigravity};
pub(crate) use codex::handle_codex_accounts;
pub(crate) use github::parse_github_login;
pub(crate) use logins::handle_logins;

use crate::AppState;
use crate::stdb_client::{MachineLifecycle, SandboxLifecycle, SandboxRecord};
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::credentials::{Access, Antigravity, Provider};
use install::Target;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn validate_payload(provider: Provider, value: &Value) -> Result<(), String> {
    files::Files::default().provider(provider, Some(value))
}

async fn save(
    state: &AppState,
    provider: Provider,
    value: &Value,
    writer: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<(), String> {
    validate_payload(provider, value)?;
    if provider == Provider::Antigravity
        && let Some(previous) = antigravity::saved(state).await?
        && Antigravity::parse(&previous)?.supersedes(&Antigravity::parse(value)?)
    {
        return distribute(state, writer).await;
    }
    state
        .store
        .set_login(&provider.name(), &value.to_string())
        .await
        .map_err(|_| "Could not persist login")?;
    distribute(state, writer).await
}

async fn remove(
    state: &AppState,
    provider: Provider,
    writer: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<(), String> {
    if provider == Provider::Antigravity {
        antigravity::cancel_all(state).await;
    }
    state
        .store
        .delete_login(&provider.name())
        .await
        .map_err(|_| "Could not remove login")?;
    distribute(state, writer).await
}

struct Snapshot {
    logins: BTreeMap<Provider, Value>,
    settings: Map<String, Value>,
    environment: BTreeMap<String, String>,
}

impl Snapshot {
    async fn read(state: &AppState) -> Result<Self, String> {
        let accounts = codex::load(state).await?;
        let mut logins = BTreeMap::new();
        for (name, raw) in state
            .store
            .list_logins()
            .await
            .map_err(|e| e.to_string())?
        {
            logins.insert(Provider::parse(&name)?, raw);
        }
        let native = logins.remove(&Provider::Codex);
        if let Some(native) = native.as_ref()
            && accounts.contains_managed(native)
        {
            return Err("Native Codex login duplicates a managed Codex account".into());
        }
        if let Some(selected) = codex::projection(accounts.source(native.as_ref()))? {
            logins.insert(Provider::Codex, selected);
        }
        let settings = state
            .store
            .get_settings()
            .await
            .map_err(|e| e.to_string())?;
        let environment = state
            .store
            .list_env_secrets()
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            logins,
            settings,
            environment,
        })
    }

    async fn running(
        &self,
        state: &AppState,
        name: &str,
        target: Target<'_>,
    ) -> Result<(), String> {
        match state.driver.status(name).await.map_err(|e| e.to_string())? {
            SandboxState::Running => self.install(state, target, false).await,
            SandboxState::Stopped | SandboxState::Missing => Ok(()),
        }
    }
}

pub(crate) async fn distribute(
    state: &AppState,
    _writer: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<(), String> {
    let snapshot = Snapshot::read(state).await?;
    let mut failures = Vec::new();
    match state.store.list_sandboxes().await {
        Err(e) => failures.push(e.to_string()),
        Ok(list) => {
            for rec in list {
                if !matches!(rec.lifecycle, SandboxLifecycle::Running(_)) {
                    continue;
                }
                if let Err(e) = snapshot
                    .running(state, &rec.sandbox_name, Target::Thread(&rec))
                    .await
                {
                    failures.push(e);
                }
            }
        }
    }
    match state.store.list_sandbox_machines().await {
        Err(e) => failures.push(e.to_string()),
        Ok(list) => {
            for rec in list {
                if rec.lifecycle != MachineLifecycle::Running {
                    continue;
                }
                let result = async {
                    let access = state.store.machine_access(&rec.launch_key).await?;
                    snapshot
                        .running(
                            state,
                            &rec.sandbox_name,
                            Target::Machine {
                                name: &rec.sandbox_name,
                                access: &access,
                            },
                        )
                        .await
                }
                .await;
                if let Err(e) = result {
                    failures.push(e);
                }
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join(", "))
    }
}

async fn prepare(state: &AppState, access: &Access) -> Result<Snapshot, String> {
    if access.providers() {
        let mut accounts = codex::load(state).await?;
        if let Err(error) = codex::renew(state, &mut accounts).await {
            tracing::warn!(%error, "proactive Codex renewal failed during activation");
        }
        if let Err(error) = antigravity::refresh_due(state).await {
            tracing::warn!(%error, "proactive Antigravity refresh failed during activation");
        }
    }
    Snapshot::read(state).await
}

pub(crate) async fn thread(
    state: &AppState,
    rec: &SandboxRecord,
    fresh: bool,
) -> Result<(), String> {
    let _writer = state.authority.lock().await;
    prepare(state, &rec.access)
        .await?
        .install(state, Target::Thread(rec), fresh)
        .await
}

pub(crate) async fn machine(
    state: &AppState,
    name: &str,
    key: &str,
    fresh: bool,
) -> Result<(), String> {
    let _writer = state.authority.lock().await;
    let access = state.store.machine_access(key).await?;
    prepare(state, &access)
        .await?
        .install(state, Target::Machine { name, access: &access }, fresh)
        .await
}

async fn maintain(state: &AppState) -> Result<(), String> {
    let writer = state.authority.lock().await;
    let mut accounts = codex::load(state).await?;
    let codex = codex::renew(state, &mut accounts).await;
    let agy = antigravity::refresh_due(state).await;
    if matches!(codex, Ok(true)) || matches!(agy, Ok(true)) {
        distribute(state, &writer).await?;
    }
    codex.map(|_| ()).and(agy.map(|_| ()))
}

pub fn spawn_worker(
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => if let Err(error) = maintain(&state).await {
                    tracing::error!(%error, "credential maintenance failed");
                },
                _ = shutdown.changed() => break,
            }
        }
    })
}
