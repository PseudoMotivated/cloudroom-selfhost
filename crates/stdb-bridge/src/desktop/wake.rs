use super::logins::{inject_saved_logins, parse_github_login};
use super::sandboxes::{SandboxViewState, WakeSource, build_view, make_store_id, parse_secrets_field};
use super::{non_empty_str, sandbox_name_for_thread};
use crate::AppState;
use crate::config::{BridgeConfig, random_hex_32};
use crate::stdb_client::{SandboxRecord, SpacetimeStore, StoreError, now_ms};
use cloudroom_lxc_driver::{
    CORE_ENV_PATH, ExecOptions, SandboxBootstrap, SandboxState, serialize_env_file,
};
use cloudroom_selfhost_protocol::{
    DesiredSandboxState, LxcObservedState, SandboxLifecycle, SandboxPort, SandboxWakePlan,
    resolve_wake_plan,
};
use http::StatusCode;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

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

pub(super) async fn observe_sandbox<'a>(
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

pub(super) fn observed_lxc_state(status: SandboxState) -> LxcObservedState {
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
    store: &SpacetimeStore,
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

async fn read_sandbox_json(state: &AppState, sandbox_name: &str, path: &str) -> Value {
    let Ok(bytes) = state.driver.pull_file(sandbox_name, path).await else {
        return Value::Object(Map::new());
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()))
}

pub(super) async fn apply_cloud_environment(
    state: &AppState,
    sandbox_name: &str,
    is_fresh_sandbox: bool,
) {
    let Ok(settings) = super::settings::get_settings(state.store.as_ref()).await else {
        return;
    };
    if let Some(email) = settings
        .get("envCommitEmail")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.chars()
                    .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\'' | '"' | '\\' | '`' | '$' | ';' | '&' | '|' | '<' | '>' | '(' | ')' ))
        })
    {
        let email = email.to_owned();
        let _ = state
            .driver
            .exec(
                sandbox_name,
                vec![
                    "runuser".to_owned(),
                    "-u".to_owned(),
                    "cloudroom-agent".to_owned(),
                    "--".to_owned(),
                    "git".to_owned(),
                    "config".to_owned(),
                    "--global".to_owned(),
                    "user.email".to_owned(),
                    email,
                ],
                ExecOptions::default(),
            )
            .await;
    }
    if let Some(mcp) = settings
        .get("envMcp")
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    {
        for path in [
            "/home/cloudroom-agent/.claude.json",
            "/home/cloudroom-agent/.mcp.json",
        ] {
            let mut root = read_sandbox_json(state, sandbox_name, path).await;
            let Some(root_obj) = root.as_object_mut() else {
                continue;
            };
            let entry = root_obj
                .entry("mcpServers".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Some(servers) = entry.as_object_mut() {
                for (k, v) in mcp {
                    servers.insert(k.clone(), v.clone());
                }
            }
            let Ok(text) = serde_json::to_string_pretty(&root) else {
                continue;
            };
            let _ = state
                .driver
                .push_file(sandbox_name, path, text.into_bytes(), Some("0600"), None, None)
                .await;
        }
        let _ = state
            .driver
            .exec(
                sandbox_name,
                vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "chown cloudroom-agent:cloudroom-agent /home/cloudroom-agent/.claude.json /home/cloudroom-agent/.mcp.json 2>/dev/null || true; chmod 0600 /home/cloudroom-agent/.claude.json /home/cloudroom-agent/.mcp.json 2>/dev/null || true".to_owned(),
                ],
                ExecOptions::default(),
            )
            .await;
    }
    if is_fresh_sandbox
        && let Some(script) = settings
            .get("envSetup")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    {
        let _ = state
            .driver
            .exec(
                sandbox_name,
                vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "install -d -m 0755 /var/lib/cloudroom-setup".to_owned(),
                ],
                ExecOptions::default(),
            )
            .await;
        let setup_script = format!("#!/usr/bin/env bash\nset -euo pipefail\n{script}");
        if state
            .driver
            .push_file(
                sandbox_name,
                "/var/lib/cloudroom-setup/setup.sh",
                setup_script.into_bytes(),
                Some("0755"),
                Some(0),
                Some(0),
            )
            .await
            .is_ok()
        {
            let _ = state
                .driver
                .push_file(
                    sandbox_name,
                    "/var/lib/cloudroom-setup/status",
                    b"running\n".to_vec(),
                    Some("0644"),
                    Some(0),
                    Some(0),
                )
                .await;
            let _ = state
                .driver
                .exec(
                    sandbox_name,
                    vec![
                        "sh".to_owned(),
                        "-c".to_owned(),
                        "nohup sh -c 'runuser -u cloudroom-agent -- /usr/bin/env bash /var/lib/cloudroom-setup/setup.sh > /var/lib/cloudroom-setup/setup.log 2>&1; code=$?; if [ \"$code\" -eq 0 ]; then printf \"ok\\n\" > /var/lib/cloudroom-setup/status.tmp; else printf \"failed (exit %s)\\n\" \"$code\" > /var/lib/cloudroom-setup/status.tmp; fi; mv /var/lib/cloudroom-setup/status.tmp /var/lib/cloudroom-setup/status' >/dev/null 2>&1 < /dev/null &".to_owned(),
                    ],
                    ExecOptions::default(),
                )
                .await;
        }
    }
}

pub(super) async fn wake_lock_for(state: &AppState, thread: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = state.wake_locks.lock().await;
    map.entry(thread.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

pub(super) async fn ensure_sandbox_awake(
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
            apply_cloud_environment(state, &sandbox_name, false).await;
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
                    apply_cloud_environment(state, &spare.name, true).await;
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
                apply_cloud_environment(state, &name, true).await;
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
