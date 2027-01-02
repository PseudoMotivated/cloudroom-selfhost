mod allocate;
mod policy;

pub(crate) use policy::requested;

use crate::http_util::sandbox_name_for_thread;
use crate::stdb_client::SandboxRecord;
use crate::{AppState, credentials};
use cloudroom_host_state::{now_ms, sha256_hex};
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::credentials::Access;
use cloudroom_selfhost_protocol::{
    DesiredSandboxState, LxcObservedState, SandboxLifecycle, SandboxWakePlan, resolve_wake_plan,
};
use serde_json::{Map, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) fn make_store_id(thread_id: &str) -> String {
    let hash = sha256_hex(thread_id.as_bytes());
    format!("st_{}", &hash[..16])
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WakeSource {
    Template,
    Spare,
    Resume,
    Reuse,
}

impl WakeSource {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Template => "template",
            Self::Spare => "spare",
            Self::Resume => "resume",
            Self::Reuse => "reuse",
        }
    }
}

pub(crate) const CORE_UNREACHABLE: &str = "The sandbox is on, but Cloudroom Core is unreachable.";
pub(crate) const LXD_UNREACHABLE: &str = "Cloudroom could not check the sandbox in LXD.";
pub(crate) const UNASSIGNED_SANDBOX: &str =
    "The sandbox exists in LXD, but Cloudroom has no matching thread record.";

pub(crate) async fn core_is_ready(state: &AppState, rec: &SandboxRecord) -> bool {
    async {
        let response = state
            .http
            .get(format!("http://127.0.0.1:{}/v1/health", rec.core_port.get()))
            .bearer_auth(&rec.core_token)
            .timeout(Duration::from_secs(1))
            .send()
            .await?
            .error_for_status()?;
        Ok::<_, reqwest::Error>(response.json::<Value>().await?["status"] == "ready")
    }
    .await
    .unwrap_or(false)
}

pub(crate) fn observed_lxc_state(status: SandboxState) -> LxcObservedState {
    match status {
        SandboxState::Missing => LxcObservedState::Missing,
        SandboxState::Stopped => LxcObservedState::Stopped,
        SandboxState::Running => LxcObservedState::Running,
    }
}

async fn wait_for_core(state: &AppState, rec: &SandboxRecord) -> bool {
    if state.timings.core_ready_timeout.is_zero() {
        return true;
    }
    tokio::time::timeout(state.timings.core_ready_timeout, async {
        while !core_is_ready(state, rec).await {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .is_ok()
}

pub(crate) async fn wake_lock_for(state: &AppState, thread: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = state.wake_locks.lock().await;
    map.entry(thread.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

pub(crate) enum Request {
    Open {
        access: Access,
        parent: Option<String>,
        session: Option<String>,
    },
    Deliver,
}

impl Request {
    pub fn desktop(body: &Map<String, Value>) -> Result<Self, String> {
        let read = |key: &str| {
            body.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Ok(Self::Open {
            access: requested(body)?,
            parent: read("parent"),
            session: read("session"),
        })
    }
}

pub(crate) struct Ready {
    pub record: SandboxRecord,
    pub source: WakeSource,
    pub duration_ms: u64,
}

pub(crate) async fn reconcile_running(state: &AppState, rec: &SandboxRecord) -> Result<(), String> {
    if state
        .driver
        .status(&rec.sandbox_name)
        .await
        .map_err(|e| e.to_string())?
        == SandboxState::Running
    {
        credentials::thread(state, rec, false).await?;
    }
    Ok(())
}

pub(crate) async fn activate(
    state: &AppState,
    thread: &str,
    request: Request,
) -> Result<Ready, String> {
    let lock = wake_lock_for(state, thread).await;
    let _guard = lock.lock().await;
    let started = Instant::now();
    let existing = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?;
    let retained = if existing.is_none() {
        state.store.policy(thread).await?
    } else {
        None
    };
    let name = existing
        .as_ref()
        .map(|r| r.sandbox_name.clone())
        .unwrap_or_else(|| sandbox_name_for_thread(thread));
    let status = state
        .driver
        .status(&name)
        .await
        .map_err(|_| LXD_UNREACHABLE)?;
    let plan = resolve_wake_plan(existing.is_some(), observed_lxc_state(status));
    let saved_access = existing
        .as_ref()
        .map(|r| r.access.clone())
        .or_else(|| retained.as_ref().map(|p| p.access.clone()));
    let (access, parent, session) = match request {
        Request::Deliver => (saved_access.ok_or("Missing thread policy")?, None, None),
        Request::Open {
            access,
            parent,
            session,
        } => (saved_access.unwrap_or(access), parent, session),
    };
    let session = session
        .or_else(|| existing.as_ref()?.session_id().map(str::to_owned))
        .or_else(|| retained.as_ref()?.session.clone());
    let parent = parent
        .or_else(|| existing.as_ref()?.parent_thread_id.clone())
        .or_else(|| retained.as_ref()?.parent.clone());
    let had_existing = existing.is_some();
    let (mut rec, source) = match (plan, existing) {
        (SandboxWakePlan::CreateFromTemplate, existing) => {
            crate::reaper::enforce_max_running(state, thread).await;
            let store_id = existing
                .as_ref()
                .map(|r| r.store_id.clone())
                .or_else(|| retained.as_ref().map(|p| p.store.clone()))
                .unwrap_or_else(|| make_store_id(thread));
            let gpu_attached = existing
                .as_ref()
                .map_or(state.config.attach_gpu_by_default, |r| r.gpu_attached);
            let (sandbox_name, core_port, core_token, source) =
                allocate::allocate(state, thread, &name, &store_id, gpu_attached).await?;
            let name_to_delete = sandbox_name.clone();
            let now = now_ms();
            let generation = existing
                .as_ref()
                .map(|r| r.generation)
                .or_else(|| retained.as_ref().map(|p| p.generation))
                .unwrap_or(0)
                + 1;
            let rec = SandboxRecord {
                thread_id: thread.into(),
                sandbox_name,
                store_id,
                core_port,
                core_url: format!("http://127.0.0.1:{}", core_port.get()),
                core_token,
                parent_thread_id: parent.clone(),
                access,
                gpu_attached,
                desired_state: DesiredSandboxState::Running,
                lifecycle: SandboxLifecycle::Provisioning,
                generation,
                created_at_ms: existing.as_ref().map_or(now, |r| r.created_at_ms),
                updated_at_ms: now,
            };
            match state.store.upsert_sandbox(rec).await {
                Ok(r) => (r, source),
                Err(e) => {
                    let _ = state.driver.delete(&name_to_delete).await;
                    return Err(e.to_string());
                }
            }
        }
        (SandboxWakePlan::Resume, Some(rec)) => {
            crate::reaper::enforce_max_running(state, thread).await;
            state
                .driver
                .start(&name)
                .await
                .map_err(|e| e.to_string())?;
            (rec, WakeSource::Resume)
        }
        (SandboxWakePlan::Reuse, Some(rec)) => (rec, WakeSource::Reuse),
        _ => return Err(UNASSIGNED_SANDBOX.into()),
    };
    if matches!(rec.lifecycle, SandboxLifecycle::Provisioning) {
        if let Err(err) = credentials::thread(state, &rec, true).await {
            let _ = state.driver.delete(&rec.sandbox_name).await;
            if !had_existing {
                let _ = state.store.delete_sandbox(thread).await;
            }
            return Err(err);
        }
        if let Err(err) = allocate::start_core(state, &rec).await {
            let _ = state.driver.delete(&rec.sandbox_name).await;
            if !had_existing {
                let _ = state.store.delete_sandbox(thread).await;
            }
            return Err(err);
        }
        if !wait_for_core(state, &rec).await {
            return Err(CORE_UNREACHABLE.into());
        }
    } else {
        if !wait_for_core(state, &rec).await {
            return Err(CORE_UNREACHABLE.into());
        }
        credentials::thread(state, &rec, false).await?;
    }
    rec.parent_thread_id = parent;
    rec.lifecycle = SandboxLifecycle::Running(session);
    rec.desired_state = DesiredSandboxState::Running;
    rec.updated_at_ms = now_ms();
    let record = state
        .store
        .upsert_sandbox(rec)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Ready {
        record,
        source,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

pub(crate) async fn activate_machine(
    state: &AppState,
    rec: &crate::stdb_client::SandboxMachineRecord,
    status: SandboxState,
) -> Result<(), String> {
    match status {
        SandboxState::Missing => return Err("Machine container is missing".into()),
        SandboxState::Stopped => {
            crate::reaper::enforce_max_running_machines(state, &rec.launch_key).await;
            state
                .driver
                .start(&rec.sandbox_name)
                .await
                .map_err(|e| e.to_string())?;
        }
        SandboxState::Running => {}
    }
    credentials::machine(state, &rec.sandbox_name, &rec.launch_key, false).await
}
