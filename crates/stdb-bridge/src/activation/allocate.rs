use super::WakeSource;
use crate::AppState;
use crate::config::BridgeConfig;
use crate::stdb_client::SandboxRecord;
use cloudroom_host_state::{lock_template_directory, random_hex_32};
use cloudroom_lxc_driver::{CORE_ENV_PATH, ExecOptions, SandboxBootstrap, serialize_env_file};
use cloudroom_selfhost_protocol::SandboxPort;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

fn bootstrap(config: &BridgeConfig, store_id: &str, core_token: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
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
    env
}

pub(super) async fn start_core(state: &AppState, rec: &SandboxRecord) -> Result<(), String> {
    let core_env = bootstrap(&state.config, &rec.store_id, &rec.core_token);
    let env = serialize_env_file(&core_env).map_err(|e| e.to_string())?;
    state
        .driver
        .push_file(
            &rec.sandbox_name,
            CORE_ENV_PATH,
            env.into_bytes(),
            Some("0640"),
            Some(0),
            Some(0),
        )
        .await
        .map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let start = state
            .driver
            .exec(
                &rec.sandbox_name,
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
        if start.exit_code() == Some(0) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("Core service could not start in the sandbox".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub(super) async fn allocate(
    state: &AppState,
    thread: &str,
    sandbox_name: &str,
    store_id: &str,
    attach_gpu: bool,
) -> Result<(String, SandboxPort, String, WakeSource), String> {
    let used_ports: Vec<u16> = state
        .store
        .list_sandboxes()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|s| s.core_port.get())
        .collect();
    let core_token = random_hex_32().map_err(|e| e.to_string())?;
    let mut labels = BTreeMap::new();
    labels.insert("thread".to_owned(), thread.to_owned());
    labels.insert("store".to_owned(), store_id.to_owned());

    let template_path = state.config.template_state_path.clone();
    let template_lock =
        tokio::task::spawn_blocking(move || lock_template_directory(&template_path, false))
            .await
            .map_err(|e| e.to_string())??;
    let active_template = state
        .config
        .resolve_active_sandbox_template()?
        .ok_or_else(|| {
            "No active sandbox template is configured; run cloudroom-self-update --template."
                .to_owned()
        })?;
    let (created_name, created_port, source) = if !attach_gpu
        && let Some(spare) = crate::spare::take(state, &active_template)
    {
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
                sandbox_name,
                crate::spare::clone_options(
                    state,
                    active_template,
                    core_port,
                    SandboxBootstrap::Spare,
                    attach_gpu,
                    labels,
                ),
            )
            .await
            .map_err(|e| e.to_string())?;
        (name, port, WakeSource::Template)
    };
    drop(template_lock);
    let valid_port = SandboxPort::new(created_port).map_err(|e| e.to_string())?;

    Ok((created_name, valid_port, core_token, source))
}
