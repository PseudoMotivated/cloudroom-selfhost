use super::logins::{inject_saved_logins, parse_github_login};
use super::{non_empty_str, sandbox_name_for_thread, unlimited_usage_response};
use crate::AppState;
use crate::config::{BridgeConfig, random_hex_32};
use crate::stdb_client::{SandboxRecord, StateStore, StoreError, now_ms, unix_ms_to_iso8601};
use cloudroom_lxc_driver::{
    CORE_ENV_PATH, ExecOptions, SandboxBootstrap, SandboxState, serialize_env_file,
};
use cloudroom_selfhost_protocol::{
    DesiredSandboxState, LxcObservedState, SandboxLifecycle, SandboxPort, SandboxWakePlan,
    resolve_wake_plan,
};
use http::StatusCode;
use ring::digest::{SHA256, digest};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn make_store_id(thread_id: &str) -> String {
    let hash = hex::encode(digest(&SHA256, thread_id.as_bytes()).as_ref());
    format!("st_{}", &hash[..16])
}

fn is_valid_session_id(candidate: &str) -> bool {
    let Some(rest) = candidate.strip_prefix("cr_") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 80
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn normalize_session_id(candidate: Option<&str>, fallback_store_id: &str) -> String {
    if let Some(s) = candidate
        && is_valid_session_id(s)
    {
        return s.to_owned();
    }
    let cleaned: String = fallback_store_id
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                b as char
            } else {
                '_'
            }
        })
        .take(77)
        .collect();
    format!("cr_{cleaned}")
}

fn parse_secrets_field(value: Option<&Value>) -> Option<Vec<String>> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
        ),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Some(Vec::new());
            }
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
                return Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect(),
                );
            }
            Some(
                trimmed
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
            )
        }
        Some(_) => None,
    }
}

fn build_reach(rec: &SandboxRecord) -> Value {
    let restricted_env = rec
        .environment_id
        .as_deref()
        .is_some_and(|s| !s.is_empty());
    let allow_mac = if restricted_env { false } else { rec.allow_mac };
    json!({
        "keys": rec.secrets,
        "environment": rec.environment_id,
        "allow_mac": allow_mac,
        "mac_jobs": allow_mac,
        "unlockable": rec.secrets.is_some() || !rec.allow_mac
    })
}

#[derive(Debug, Clone, Copy)]
enum WakeSource {
    Template,
    Spare,
    Resume,
    Reuse,
}

impl WakeSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Template => "template",
            Self::Spare => "spare",
            Self::Resume => "resume",
            Self::Reuse => "reuse",
        }
    }
}

enum SandboxViewState<'a> {
    New,
    Awake {
        record: &'a SandboxRecord,
        startup: Option<(WakeSource, u64)>,
    },
    Asleep(Option<&'a SandboxRecord>),
    Failed { generation: u64, issue: &'static str },
    Archived,
    Deleted,
}

fn build_view(thread: &str, view: SandboxViewState<'_>) -> Value {
    let (state_str, generation, awake_record, startup, issue) = match view {
        SandboxViewState::New => ("new", 1, None, None, None),
        SandboxViewState::Awake { record, startup } => {
            ("awake", record.generation, Some(record), startup, None)
        }
        SandboxViewState::Asleep(rec) => ("asleep", rec.map(|r| r.generation).unwrap_or(1), None, None, None),
        SandboxViewState::Failed { generation, issue } => ("failed", generation, None, None, Some(issue)),
        SandboxViewState::Archived => ("archived", 1, None, None, None),
        SandboxViewState::Deleted => ("deleted", 1, None, None, None),
    };

    let mut obj = Map::new();
    obj.insert("thread".to_owned(), json!(thread));
    obj.insert("state".to_owned(), json!(state_str));
    obj.insert("generation".to_owned(), json!(generation));
    obj.insert("issue".to_owned(), json!(issue));
    obj.insert("vps".to_owned(), json!(false));
    if let Some(r) = awake_record {
        obj.insert("origin".to_owned(), json!(r.core_url));
        obj.insert("coreUrl".to_owned(), json!(r.core_url));
        obj.insert("token".to_owned(), json!(r.core_token));
        obj.insert("reach".to_owned(), build_reach(r));
    }
    if let Some((source, duration_ms)) = startup {
        obj.insert(
            "startup".to_owned(),
            json!({ "source": source.as_str(), "duration_ms": duration_ms }),
        );
    }
    Value::Object(obj)
}

pub(super) async fn safe_status(state: &AppState, name: &str) -> SandboxState {
    state
        .driver
        .status(name)
        .await
        .unwrap_or(SandboxState::Missing)
}

const CORE_UNREACHABLE: &str = "The sandbox is on, but Cloudroom Core is unreachable.";
const LXD_UNREACHABLE: &str = "Cloudroom could not check the sandbox in LXD.";
const UNASSIGNED_SANDBOX: &str = "The sandbox exists in LXD, but Cloudroom has no matching thread record.";

async fn core_is_ready(state: &AppState, rec: &SandboxRecord) -> bool {
    async {
        let response = state.http
            .get(format!("http://127.0.0.1:{}/v1/health", rec.core_port.get()))
            .bearer_auth(&rec.core_token)
            .timeout(Duration::from_secs(1))
            .send().await?.error_for_status()?;
        Ok::<_, reqwest::Error>(response.json::<Value>().await?["status"] == "ready")
    }.await.unwrap_or(false)
}

async fn observe_sandbox<'a>(
    state: &AppState,
    thread: &str,
    record: Option<&'a SandboxRecord>,
) -> SandboxViewState<'a> {
    let name = record.map(|r| r.sandbox_name.clone()).unwrap_or_else(|| sandbox_name_for_thread(thread));
    let generation = record.map_or(1, |r| r.generation);
    match (state.driver.status(&name).await, record) {
        (Ok(SandboxState::Running), Some(rec)) if core_is_ready(state, rec).await => {
            SandboxViewState::Awake { record: rec, startup: None }
        }
        (Ok(SandboxState::Running), Some(_)) => SandboxViewState::Failed { generation, issue: CORE_UNREACHABLE },
        (Ok(SandboxState::Stopped), Some(rec)) => SandboxViewState::Asleep(Some(rec)),
        (Ok(SandboxState::Missing), _) => SandboxViewState::New,
        (Ok(_), None) => SandboxViewState::Failed { generation, issue: UNASSIGNED_SANDBOX },
        (Err(_), _) => SandboxViewState::Failed { generation, issue: LXD_UNREACHABLE },
    }
}

fn observed_lxc_state(status: SandboxState) -> LxcObservedState {
    match status {
        SandboxState::Missing => LxcObservedState::Missing,
        SandboxState::Stopped => LxcObservedState::Stopped,
        SandboxState::Running => LxcObservedState::Running,
    }
}

async fn wait_for_core(state: &AppState, rec: &SandboxRecord) -> bool {
    if state.core_ready_timeout.is_zero() {
        return true;
    }
    tokio::time::timeout(state.core_ready_timeout, async {
        while !core_is_ready(state, rec).await {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .is_ok()
}

async fn build_core_env(
    config: &BridgeConfig,
    store: &dyn StateStore,
    store_id: &str,
    core_token: &str,
    secrets: Option<&[String]>,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut env = BTreeMap::new();
    let saved = store.list_env_secrets().await?;
    for (k, v) in saved {
        let allowed = match secrets {
            None => true,
            Some(list) => list.iter().any(|entry| entry == &k),
        };
        if allowed {
            env.insert(k, v);
        }
    }
    if !env.contains_key("GH_TOKEN") {
        let gh_allowed = match secrets {
            None => true,
            Some(list) => list.iter().any(|entry| entry == "GH_TOKEN"),
        };
        if gh_allowed
            && let Ok(logins) = store.list_logins().await
            && let Some(raw_gh) = logins.get("github")
            && let Some(parsed) = parse_github_login(raw_gh)
        {
            env.insert("GH_TOKEN".to_owned(), parsed.token);
        }
    }
    env.insert("CLOUDROOM_LISTEN".to_owned(), "127.0.0.1:9840".to_owned());
    env.insert("CLOUDROOM_STORE".to_owned(), store_id.to_owned());
    env.insert(
        "CLOUDROOM_STATE_DIR".to_owned(),
        "/var/lib/cloudroom/history".to_owned(),
    );
    env.insert(
        "CLOUDROOM_ACCOUNT_HOME".to_owned(),
        "/home/cloudroom-agent".to_owned(),
    );
    env.insert(
        "CLOUDROOM_API_URL".to_owned(),
        config.core_callback_url.clone(),
    );
    env.insert("CLOUDROOM_TOKEN".to_owned(), core_token.to_owned());
    env.insert("CLOUDROOM_LOCAL_HISTORY".to_owned(), "1".to_owned());
    Ok(env)
}

async fn wake_lock_for(state: &AppState, thread: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = state.wake_locks.lock().await;
    map.entry(thread.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

async fn ensure_sandbox_awake(
    state: &AppState,
    thread: &str,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let lock = wake_lock_for(state, thread).await;
    let _guard = lock.lock().await;

    let started = Instant::now();
    let existing = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?;
    let sandbox_name = existing
        .as_ref()
        .map(|r| r.sandbox_name.clone())
        .unwrap_or_else(|| sandbox_name_for_thread(thread));
    let status = state
        .driver
        .status(&sandbox_name)
        .await
        .map_err(|_| LXD_UNREACHABLE.to_owned())?;
    let plan = resolve_wake_plan(existing.is_some(), observed_lxc_state(status));

    let (mut record, source, target_session) = match (plan, existing) {
        (SandboxWakePlan::OrphanedExisting(_), _) => {
            return Ok((
                StatusCode::OK,
                build_view(
                    thread,
                    SandboxViewState::Failed {
                        generation: 1,
                        issue: UNASSIGNED_SANDBOX,
                    },
                ),
            ));
        }
        (SandboxWakePlan::Reuse, Some(mut rec)) => {
            let next_session = non_empty_str(body.get("session"))
                .or_else(|| rec.session_id().map(ToOwned::to_owned));
            if let Some(p) = non_empty_str(body.get("parent")) {
                rec.parent_thread_id = Some(p);
            }
            rec.desired_state = DesiredSandboxState::Running;
            rec.lifecycle = SandboxLifecycle::Running(next_session.clone());
            rec.updated_at_ms = now_ms();
            (rec, WakeSource::Reuse, next_session)
        }
        (SandboxWakePlan::Resume, Some(mut rec)) => {
            crate::reaper::enforce_max_running(state, thread).await;
            state
                .driver
                .start(&sandbox_name)
                .await
                .map_err(|e| e.to_string())?;
            inject_saved_logins(state, &sandbox_name).await;
            let next_session = non_empty_str(body.get("session"))
                .or_else(|| rec.session_id().map(ToOwned::to_owned));
            if let Some(p) = non_empty_str(body.get("parent")) {
                rec.parent_thread_id = Some(p);
            }
            rec.desired_state = DesiredSandboxState::Running;
            rec.lifecycle = SandboxLifecycle::Running(next_session.clone());
            rec.updated_at_ms = now_ms();
            (rec, WakeSource::Resume, next_session)
        }
        (SandboxWakePlan::CreateFromTemplate, existing) => {
            crate::reaper::enforce_max_running(state, thread).await;
            let used_ports: Vec<u16> = state
                .store
                .list_sandboxes()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|s| s.core_port.get())
                .collect();
            let core_token = random_hex_32().map_err(|e| e.to_string())?;
            let store_id = existing
                .as_ref()
                .map(|r| r.store_id.clone())
                .unwrap_or_else(|| make_store_id(thread));
            let secrets = existing
                .as_ref()
                .map(|r| r.secrets.clone())
                .unwrap_or_else(|| parse_secrets_field(body.get("secrets")));
            let environment_id = existing
                .as_ref()
                .and_then(|r| r.environment_id.clone())
                .or_else(|| non_empty_str(body.get("environment_id")));
            let allow_mac = existing
                .as_ref()
                .map(|r| r.allow_mac)
                .unwrap_or_else(|| body.get("allow_mac").and_then(Value::as_bool).unwrap_or(true));
            let attach_gpu = existing
                .as_ref()
                .map(|r| r.gpu_attached)
                .unwrap_or(state.config.attach_gpu_by_default);

            let core_env = build_core_env(
                &state.config,
                state.store.as_ref(),
                &store_id,
                &core_token,
                secrets.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?;

            let mut labels = BTreeMap::new();
            labels.insert("thread".to_owned(), thread.to_owned());
            labels.insert("store".to_owned(), store_id.clone());

            let template_path = state.config.template_state_path.clone();
            let template_lock = tokio::task::spawn_blocking(move || {
                crate::state_cli::lock_template_directory(&template_path, false)
            })
            .await
            .map_err(|e| e.to_string())??;
            let active_template = state
                .config
                .resolve_active_sandbox_template()?
                .ok_or_else(|| {
                    "No active sandbox template is configured; run cloudroom-self-update --template."
                        .to_owned()
                })?;
            let mut claimed = None;
            if !attach_gpu && let Some(spare) = crate::spare::take(state, &active_template) {
                let activate = async {
                    let env = serialize_env_file(&core_env).map_err(|e| e.to_string())?;
                    state
                        .driver
                        .push_file(
                            &spare.name,
                            CORE_ENV_PATH,
                            env.into_bytes(),
                            Some("0640"),
                            Some(0),
                            Some(0),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    inject_saved_logins(state, &spare.name).await;
                    let start = state
                        .driver
                        .exec(
                            &spare.name,
                            vec![
                                "systemctl".into(),
                                "start".into(),
                                "cloudroom.service".into(),
                            ],
                            ExecOptions {
                                timeout_ms: Some(5_000),
                                ..ExecOptions::default()
                            },
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    if start.exit_code() != Some(0) {
                        return Err("Core service could not start in the spare".to_owned());
                    }
                    Ok::<_, String>(())
                }
                .await;
                match activate {
                    Ok(()) => claimed = Some(spare),
                    Err(error) => {
                        tracing::warn!(%error, sandbox = %spare.name, "could not claim the sandbox spare");
                        state
                            .driver
                            .delete(&spare.name)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
            let (created_name, created_port, source) = if let Some(spare) = claimed {
                (spare.name, spare.port, WakeSource::Spare)
            } else {
                let core_port = state
                    .driver
                    .allocate_port(&used_ports)
                    .await
                    .map_err(|e| e.to_string())?;
                let (name, port) = state
                    .driver
                    .create(
                        &sandbox_name,
                        crate::spare::clone_options(
                            state,
                            active_template,
                            core_port,
                            SandboxBootstrap::Thread(core_env),
                            attach_gpu,
                            labels,
                        ),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                inject_saved_logins(state, &name).await;
                (name, port, WakeSource::Template)
            };
            drop(template_lock);
            let valid_port = SandboxPort::new(created_port).map_err(|e| e.to_string())?;

            let now = now_ms();
            let initial_session = non_empty_str(body.get("session"))
                .or_else(|| existing.as_ref().and_then(|r| r.session_id().map(ToOwned::to_owned)));
            let rec = SandboxRecord {
                thread_id: thread.to_owned(),
                sandbox_name: created_name,
                store_id,
                core_port: valid_port,
                core_url: format!("http://127.0.0.1:{}", valid_port.get()),
                core_token,
                parent_thread_id: non_empty_str(body.get("parent"))
                    .or_else(|| existing.as_ref().and_then(|r| r.parent_thread_id.clone())),
                environment_id,
                secrets,
                allow_mac,
                gpu_attached: attach_gpu,
                desired_state: DesiredSandboxState::Running,
                lifecycle: SandboxLifecycle::Provisioning,
                generation: existing.as_ref().map(|r| r.generation).unwrap_or(1),
                created_at_ms: existing.as_ref().map(|r| r.created_at_ms).unwrap_or(now),
                updated_at_ms: now,
            };
            (rec, source, initial_session)
        }
        (_, None) => {
            return Err(format!(
                "Invariant violation: wake plan '{plan:?}' requires an existing sandbox record."
            ));
        }
    };

    record = state
        .store
        .upsert_sandbox(record)
        .await
        .map_err(|e| e.to_string())?;
    if !wait_for_core(state, &record).await {
        return Ok((
            StatusCode::OK,
            build_view(
                thread,
                SandboxViewState::Failed {
                    generation: record.generation,
                    issue: CORE_UNREACHABLE,
                },
            ),
        ));
    }
    if matches!(record.lifecycle, SandboxLifecycle::Provisioning) {
        record.lifecycle = SandboxLifecycle::Running(target_session);
        record.updated_at_ms = now_ms();
        record = state
            .store
            .upsert_sandbox(record)
            .await
            .map_err(|e| e.to_string())?;
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    Ok((
        StatusCode::OK,
        build_view(
            thread,
            SandboxViewState::Awake {
                record: &record,
                startup: Some((source, duration_ms)),
            },
        ),
    ))
}

pub(super) async fn handle_sandboxes(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "wake" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let state = state.clone();
            let body = body.clone();
            tokio::spawn(async move { ensure_sandbox_awake(&state, &thread, &body).await })
                .await.map_err(|e| e.to_string())?
        }
        "awake" => {
            let records = state.store.list_sandboxes().await.map_err(|e| e.to_string())?;
            let mut sandboxes = Vec::new();
            for rec in records {
                if safe_status(state, &rec.sandbox_name).await == SandboxState::Running {
                    sandboxes.push(json!({
                        "thread": rec.thread_id,
                        "origin": rec.core_url,
                        "token": rec.core_token
                    }));
                }
            }
            Ok((
                StatusCode::OK,
                json!({
                    "sandboxes": sandboxes,
                    "runs": [],
                    "recheck_ms": 15_000
                }),
            ))
        }
        "lookup" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "mode" => Ok((
            StatusCode::OK,
            json!({
                "sandboxes": true,
                "limited": false,
                "queue": null,
                "region_blocked": false,
                "capacity": null,
                "plan": "self-hosted",
                "preload": false,
                "failed_renewal": null,
                "recheck_ms": 300_000
            }),
        )),
        "usage" => Ok((StatusCode::OK, unlimited_usage_response())),
        "usage_wave" => Ok((StatusCode::OK, json!({ "wave": null }))),
        "usage_view" => Ok((
            StatusCode::OK,
            json!({
                "plan": "self-hosted",
                "credits": 0,
                "credits_limit": 999_999,
                "threads_left": 999_999,
                "threads_hour_left": 999_999,
                "rows": []
            }),
        )),
        "thread_credits" => Ok((
            StatusCode::OK,
            json!({
                "since": unix_ms_to_iso8601(now_ms()),
                "credits": 0,
                "minutes": [],
                "gpu": []
            }),
        )),
        "capabilities" => Ok((StatusCode::OK, json!({ "capabilities": null }))),
        "warm" => {
            state.refill_spare.notify_one();
            Ok((StatusCode::OK, json!({ "ok": true, "recheck_ms": 300_000 })))
        }
        "secrets" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((
                    StatusCode::OK,
                    json!({
                        "secrets": null,
                        "keys": null,
                        "allow_mac": false,
                        "mac_jobs": false,
                        "found": false,
                        "environment": null,
                        "unlockable": false
                    }),
                ));
            };
            let restricted_env = rec
                .environment_id
                .as_deref()
                .is_some_and(|s| !s.is_empty());
            let allow_mac = if restricted_env { false } else { rec.allow_mac };
            let secrets_val = if restricted_env {
                json!([])
            } else {
                json!(rec.secrets)
            };
            Ok((
                StatusCode::OK,
                json!({
                    "secrets": secrets_val,
                    "keys": rec.secrets,
                    "allow_mac": allow_mac,
                    "mac_jobs": allow_mac,
                    "found": true,
                    "environment": rec.environment_id,
                    "unlockable": rec.secrets.is_some() || !rec.allow_mac
                }),
            ))
        }
        "allow_mac" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox not found." })));
            };
            rec.allow_mac = true;
            rec.updated_at_ms = now_ms();
            state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true, "allow_mac": true })))
        }
        "unlock_access" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox not found." })));
            };
            rec.secrets = None;
            rec.allow_mac = true;
            rec.updated_at_ms = now_ms();
            state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "ok": true, "secrets": null, "allow_mac": true }),
            ))
        }
        "children" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let children: Vec<Value> = state
                .store
                .list_children(&thread)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|rec| {
                    json!({
                        "thread": rec.thread_id,
                        "sandboxName": rec.sandbox_name,
                        "coreUrl": rec.core_url,
                        "origin": rec.core_url,
                        "storeId": rec.store_id,
                        "session": rec.session_id(),
                        "parent": rec.parent_thread_id,
                        "environment": rec.environment_id,
                        "gpuAttached": rec.gpu_attached,
                        "createdAt": rec.created_at_ms,
                        "updatedAt": rec.updated_at_ms
                    })
                })
                .collect();
            Ok((StatusCode::OK, json!({ "children": children })))
        }
        "stop" | "archive" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let (desired, view) = if action == "archive" {
                (DesiredSandboxState::Archived, SandboxViewState::Archived)
            } else {
                (DesiredSandboxState::Stopped, SandboxViewState::Asleep(None))
            };
            if let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                let status = safe_status(state, &rec.sandbox_name).await;
                if status == SandboxState::Running {
                    state
                        .driver
                        .stop(&rec.sandbox_name, false)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let next_lifecycle = rec.lifecycle.clone().after_stop(observed_lxc_state(status));
                state
                    .store
                    .update_sandbox_state(&thread, desired, next_lifecycle)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "restore" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "delete" | "remove" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            if let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                let status = safe_status(state, &rec.sandbox_name).await;
                if status == SandboxState::Running {
                    state
                        .driver
                        .stop(&rec.sandbox_name, true)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                if status != SandboxState::Missing {
                    state
                        .driver
                        .delete(&rec.sandbox_name)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                state.store.delete_sandbox(&thread).await.map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, build_view(&thread, SandboxViewState::Deleted)))
        }
        "label" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            if let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                if let Some(s) = non_empty_str(body.get("session")) {
                    rec.lifecycle = rec.lifecycle.with_session(Some(s));
                }
                if body.get("parent") == Some(&Value::Null) {
                    rec.parent_thread_id = None;
                } else if let Some(p) = non_empty_str(body.get("parent")) {
                    rec.parent_thread_id = Some(p);
                }
                rec.updated_at_ms = now_ms();
                state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, json!({ "saved": true })))
        }
        "threads" => {
            let sandboxes = state.store.list_sandboxes().await.map_err(|e| e.to_string())?;
            let threads: Vec<Value> = sandboxes
                .into_iter()
                .map(|rec| {
                    let created_iso = unix_ms_to_iso8601(rec.created_at_ms);
                    let updated_iso = unix_ms_to_iso8601(rec.updated_at_ms);
                    json!({
                        "thread": rec.thread_id,
                        "session": normalize_session_id(rec.session_id(), &rec.store_id),
                        "project": "personal",
                        "project_name": null,
                        "repository": null,
                        "title": null,
                        "state": "open",
                        "sandbox": rec.sandbox_name,
                        "harness": null,
                        "model": null,
                        "reasoning": null,
                        "parent": rec.parent_thread_id,
                        "parent_state": null,
                        "loop": false,
                        "pinned_at": null,
                        "created_at": created_iso,
                        "woke_at": updated_iso,
                        "updated_at": updated_iso
                    })
                })
                .collect();
            Ok((
                StatusCode::OK,
                json!({
                    "threads": threads,
                    "next": "",
                    "more": false,
                    "recheck_ms": 60_000,
                    "recheck_offline_ms": 600_000
                }),
            ))
        }
        "records" => Ok((StatusCode::OK, json!({ "records": [], "more": false }))),
        "local" => Ok((StatusCode::OK, json!({ "saved": true }))),
        "move" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "from_copy" | "codex" => Ok((StatusCode::OK, json!({ "ok": true }))),
        "github" => {
            if let Some(thread) = non_empty_str(body.get("thread"))
                && let Ok(Some(rec)) = state.store.get_sandbox(&thread).await
                && safe_status(state, &rec.sandbox_name).await == SandboxState::Running
            {
                inject_saved_logins(state, &rec.sandbox_name).await;
            }
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        _ => {
            let label = if action.is_empty() { "(empty)" } else { action };
            Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("Unknown sandbox action: {label}") }),
            ))
        }
    }
}

pub(super) async fn handle_vps(_state: &AppState, body: &Map<String, Value>) -> Result<Value, String> {
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");

    if action == "code" {
        return Ok(json!({ "code": "SELFHOST", "expiresAt": null }));
    }

    Ok(json!({
        "connected": false,
        "name": null,
        "useForCloud": false,
        "fallback": false,
        "busy": null,
        "state": "disconnected",
        "critical": null,
        "health": null
    }))
}
