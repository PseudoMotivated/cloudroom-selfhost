mod env;
mod exec;
mod health;

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use http::Method;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;

use crate::client::{LxcClient, LxcRequestOptions, RequestBody, encode_uri_component};
use crate::error::LxcError;
use crate::types::{
    CreateCanaryOptions, CreateMachineOptions, CreateSandboxOptions, InstanceConfig,
    SandboxBootstrap, SandboxState, SandboxSummary,
};

use self::env::{LxcInstance, extract_core_port, has_gpu_device, is_cloudroom_sandbox, map_state};
pub use self::env::{serialize_env_file, validate_sandbox_name};

pub const PORT_MIN: u16 = 20_000;
pub const PORT_MAX: u16 = 29_999;
pub const CORE_PORT_INTERNAL: u16 = 9840;
pub const CORE_ENV_PATH: &str = "/etc/cloudroom/core.env";

const CORE_ENV_MODE: &str = "0640";
const DEFAULT_PIDS_LIMIT: &str = "8192";
const START_TIMEOUT_SECONDS: u64 = 30;
const STOP_TIMEOUT_SECONDS: u64 = 30;

async fn can_bind_loopback_port(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).await.is_ok()
}

fn is_graceful_stop_timeout(err: &LxcError) -> bool {
    match err {
        LxcError::Timeout(_) => true,
        LxcError::Api { message, .. } => {
            let lower = message.to_ascii_lowercase();
            lower.contains("context deadline exceeded") || lower.contains("timed out")
        }
        _ => false,
    }
}

fn validate_instance_name(name: &str) -> Result<(), LxcError> {
    if name.len() > 63
        || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || name.ends_with('-')
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(LxcError::InvalidInput(format!(
            "Invalid LXD instance name: {name:?}"
        )));
    }
    Ok(())
}

fn sandbox_config(
    labels: BTreeMap<String, String>,
    memory_limit: Option<String>,
    cpu_limit: Option<String>,
    pids_limit: Option<String>,
) -> Map<String, Value> {
    let mut config = Map::new();
    for (raw_key, value) in labels {
        let key = if raw_key.starts_with("user.cloudroom.") {
            raw_key
        } else {
            format!("user.cloudroom.{raw_key}")
        };
        config.insert(key, Value::String(value));
    }

    if let Some(mem) = memory_limit.filter(|s| !s.is_empty()) {
        config.insert("limits.memory".to_owned(), Value::String(mem));
    }
    if let Some(cpu) = cpu_limit.filter(|s| !s.is_empty()) {
        config.insert("limits.cpu".to_owned(), Value::String(cpu));
    }

    config.insert(
        "security.privileged".to_owned(),
        Value::String("false".to_owned()),
    );
    config.insert(
        "security.nesting".to_owned(),
        Value::String("true".to_owned()),
    );
    let pids_limit = pids_limit
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PIDS_LIMIT.to_owned());
    config.insert("limits.processes".to_owned(), Value::String(pids_limit));
    config.insert(
        "user.cloudroom.sandbox".to_owned(),
        Value::String("true".to_owned()),
    );
    config
}

fn sandbox_devices(attach_gpu: bool, storage_pool: Option<String>) -> Map<String, Value> {
    let mut devices = Map::new();
    if attach_gpu {
        devices.insert("gpu".to_owned(), json!({ "type": "gpu" }));
    }
    if let Some(pool) = storage_pool.filter(|s| !s.is_empty()) {
        devices.insert(
            "root".to_owned(),
            json!({
                "path": "/",
                "type": "disk",
                "pool": pool,
            }),
        );
    }
    devices
}

fn instance_proxy(port: u16) -> Value {
    let address = format!("tcp:127.0.0.1:{port}");
    json!({
        "type": "proxy",
        "bind": "instance",
        "listen": address,
        "connect": address,
    })
}

#[derive(Debug, Clone)]
pub struct LxcSandboxDriver {
    pub(super) client: LxcClient,
}

impl LxcSandboxDriver {
    pub fn auto() -> Result<Self, LxcError> {
        Ok(Self {
            client: LxcClient::auto()?,
        })
    }

    #[must_use]
    pub fn new(socket_path: impl Into<String>) -> Self {
        Self {
            client: LxcClient::new(socket_path),
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.client = self.client.with_timeout(timeout);
        self
    }

    #[must_use]
    pub fn client(&self) -> &LxcClient {
        &self.client
    }

    #[must_use]
    pub fn socket_path(&self) -> &str {
        self.client.socket_path()
    }

    async fn inspect(&self, name: &str) -> Result<Option<LxcInstance>, LxcError> {
        validate_instance_name(name)?;
        let path = format!("/1.0/instances/{}", encode_uri_component(name));
        match self
            .client
            .sync::<LxcInstance>(Method::GET, &path, LxcRequestOptions::default())
            .await
        {
            Ok(instance) => Ok(instance),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn send_stop_state(&self, path: &str, force: bool) -> Result<(), LxcError> {
        let res = self
            .client
            .async_operation::<Value>(
                Method::PUT,
                path,
                LxcRequestOptions {
                    body: RequestBody::Json(json!({
                        "action": "stop",
                        "timeout": STOP_TIMEOUT_SECONDS,
                        "force": force,
                    })),
                    ..Default::default()
                },
                None,
            )
            .await;

        match res {
            Ok(_) => Ok(()),
            Err(err) if err.is_not_found() => Ok(()),
            Err(LxcError::Api { ref message, .. })
                if message.to_ascii_lowercase().contains("already stopped") =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub async fn list(&self, prefix: Option<&str>) -> Result<Vec<SandboxSummary>, LxcError> {
        let instances = self
            .client
            .sync::<Vec<LxcInstance>>(
                Method::GET,
                "/1.0/instances?recursion=1",
                LxcRequestOptions::default(),
            )
            .await?
            .unwrap_or_default();

        let mut out: Vec<SandboxSummary> = instances
            .into_iter()
            .filter(is_cloudroom_sandbox)
            .filter(|inst| prefix.is_none_or(|p| inst.name.starts_with(p)))
            .map(|inst| {
                let core_port = extract_core_port(&inst);
                let gpu_attached = has_gpu_device(&inst);
                let status = map_state(inst.status.as_deref());
                SandboxSummary {
                    name: inst.name,
                    status,
                    core_port,
                    gpu_attached,
                }
            })
            .collect();

        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub async fn list_with_config(&self) -> Result<Vec<InstanceConfig>, LxcError> {
        self.client
            .sync(
                Method::GET,
                "/1.0/instances?recursion=1",
                LxcRequestOptions::default(),
            )
            .await?
            .ok_or_else(|| LxcError::Api {
                message: "Instance list response did not contain metadata".to_owned(),
                status: 200,
                error_code: None,
            })
    }

    pub async fn status(&self, name: &str) -> Result<SandboxState, LxcError> {
        Ok(match self.inspect(name).await? {
            Some(instance) => map_state(instance.status.as_deref()),
            None => SandboxState::Missing,
        })
    }

    pub async fn get_core_port(&self, name: &str) -> Result<Option<u16>, LxcError> {
        validate_sandbox_name(name)?;
        Ok(self
            .inspect(name)
            .await?
            .and_then(|instance| extract_core_port(&instance)))
    }

    pub async fn create(
        &self,
        name: &str,
        options: CreateSandboxOptions,
    ) -> Result<(String, u16), LxcError> {
        validate_sandbox_name(name)?;
        if options.template.trim().is_empty() {
            return Err(LxcError::InvalidInput(
                "Sandbox template name is required.".to_owned(),
            ));
        }
        if options.core_port == 0 {
            return Err(LxcError::InvalidInput(format!(
                "Invalid core_port: {}",
                options.core_port
            )));
        }

        let serialized_env = match options.bootstrap {
            SandboxBootstrap::Thread(env) => Some(serialize_env_file(&env)?),
            SandboxBootstrap::Spare => None,
        };

        let mut config = sandbox_config(
            options.labels,
            options.memory_limit,
            options.cpu_limit,
            options.pids_limit,
        );
        config.insert(
            "user.cloudroom.port".to_owned(),
            Value::String(options.core_port.to_string()),
        );

        let mut devices = sandbox_devices(options.attach_gpu, options.storage_pool);
        devices.insert(
            "core-api".to_owned(),
            json!({
                "type": "proxy",
                "listen": format!("tcp:127.0.0.1:{}", options.core_port),
                "connect": format!("tcp:127.0.0.1:{CORE_PORT_INTERNAL}"),
            }),
        );
        if let Some(cb_port) = options.callback_port.filter(|&p| p > 0) {
            devices.insert("core-callback".to_owned(), instance_proxy(cb_port));
        }
        self.clone_template(
            name,
            options.template,
            options.profiles,
            config,
            devices,
            false,
        )
        .await?;

        let init_result = async {
            if let Some(env) = serialized_env {
                self.push_file(
                    name,
                    CORE_ENV_PATH,
                    env.into_bytes(),
                    Some(CORE_ENV_MODE),
                    Some(0),
                    Some(0),
                )
                .await?;
            } else {
                match self.pull_file(name, CORE_ENV_PATH).await {
                    Err(err) if err.is_not_found() => {}
                    Err(err) => return Err(err),
                    Ok(_) => {
                        return Err(LxcError::InvalidInput(
                            "Spare template already contains per-thread Core settings".to_owned(),
                        ));
                    }
                }
            }
            self.start(name).await
        }
        .await;

        self.finish_create(name, init_result).await?;
        Ok((name.to_owned(), options.core_port))
    }

    pub async fn create_machine(
        &self,
        name: &str,
        options: CreateMachineOptions,
    ) -> Result<String, LxcError> {
        validate_sandbox_name(name)?;
        if options.template.trim().is_empty() {
            return Err(LxcError::InvalidInput(
                "Sandbox template name is required.".to_owned(),
            ));
        }
        if options.machine_gate_port == 0 {
            return Err(LxcError::InvalidInput(
                "Invalid machine_gate_port: 0".to_owned(),
            ));
        }

        let mut config = sandbox_config(
            options.labels,
            options.memory_limit,
            options.cpu_limit,
            options.pids_limit,
        );
        config.insert("user.cloudroom.machine".to_owned(), json!("true"));

        let mut devices = sandbox_devices(options.attach_gpu, options.storage_pool);
        devices.insert(
            "machine-gate".to_owned(),
            instance_proxy(options.machine_gate_port),
        );
        devices.insert("core-api".to_owned(), json!({ "type": "none" }));

        self.clone_template(
            name,
            options.template,
            options.profiles,
            config,
            devices,
            false,
        )
        .await?;

        let init_result = async {
            match self.pull_file(name, CORE_ENV_PATH).await {
                Ok(_) => self.delete_file(name, CORE_ENV_PATH).await?,
                Err(err) if err.is_not_found() => {}
                Err(err) => return Err(err),
            }
            self.start(name).await
        }
        .await;
        self.finish_create(name, init_result).await?;
        Ok(name.to_owned())
    }

    pub async fn create_canary(
        &self,
        name: &str,
        opts: CreateCanaryOptions,
    ) -> Result<(), LxcError> {
        validate_sandbox_name(name)?;
        validate_instance_name(&opts.template)?;
        if opts.profile.trim().is_empty() || opts.callback_port == 0 {
            return Err(LxcError::InvalidInput(
                "Canary requires a profile and a nonzero callback port".to_owned(),
            ));
        }

        let config = Map::from_iter([
            ("security.privileged".to_owned(), json!("false")),
            ("security.nesting".to_owned(), json!("true")),
            ("user.cloudroom.canary".to_owned(), json!("true")),
        ]);
        let devices = Map::from_iter([(
            "core-callback".to_owned(),
            instance_proxy(opts.callback_port),
        )]);
        self.clone_template(
            name,
            opts.template,
            vec![opts.profile],
            config,
            devices,
            true,
        )
        .await?;
        let init_result = async {
            self.push_file(
                name,
                CORE_ENV_PATH,
                opts.core_env,
                Some(CORE_ENV_MODE),
                Some(0),
                Some(0),
            )
            .await?;
            self.start(name).await
        }
        .await;
        self.finish_create(name, init_result).await
    }

    async fn clone_template(
        &self,
        name: &str,
        template: String,
        profiles: Vec<String>,
        config: Map<String, Value>,
        devices: Map<String, Value>,
        ephemeral: bool,
    ) -> Result<(), LxcError> {
        let mut body = Map::new();
        body.insert("name".to_owned(), Value::String(name.to_owned()));
        body.insert("type".to_owned(), Value::String("container".to_owned()));
        body.insert(
            "source".to_owned(),
            json!({
                "type": "copy",
                "source": template,
                "instance_only": true,
            }),
        );
        body.insert("ephemeral".to_owned(), Value::Bool(ephemeral));
        body.insert("config".to_owned(), Value::Object(config));
        body.insert("devices".to_owned(), Value::Object(devices));
        if !profiles.is_empty() {
            body.insert("profiles".to_owned(), json!(profiles));
        }

        self.client
            .async_operation::<Value>(
                Method::POST,
                "/1.0/instances",
                LxcRequestOptions {
                    body: RequestBody::Json(Value::Object(body)),
                    ..Default::default()
                },
                None,
            )
            .await?;
        Ok(())
    }

    async fn finish_create(
        &self,
        name: &str,
        init_result: Result<(), LxcError>,
    ) -> Result<(), LxcError> {
        if let Err(err) = init_result {
            if let Err(cleanup_err) = self.delete(name).await {
                tracing::warn!(
                    sandbox = %name,
                    error = %cleanup_err,
                    "Best-effort sandbox rollback delete failed"
                );
            }
            return Err(err);
        }
        Ok(())
    }

    pub async fn start(&self, name: &str) -> Result<(), LxcError> {
        validate_sandbox_name(name)?;
        let path = format!("/1.0/instances/{}/state", encode_uri_component(name));
        self.client
            .async_operation::<Value>(
                Method::PUT,
                &path,
                LxcRequestOptions {
                    body: RequestBody::Json(json!({
                        "action": "start",
                        "timeout": START_TIMEOUT_SECONDS,
                    })),
                    ..Default::default()
                },
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn stop(&self, name: &str, force: bool) -> Result<(), LxcError> {
        validate_sandbox_name(name)?;
        let path = format!("/1.0/instances/{}/state", encode_uri_component(name));
        let res = self.send_stop_state(&path, force).await;

        match res {
            Ok(()) => Ok(()),
            Err(err) if !force && is_graceful_stop_timeout(&err) => {
                tracing::warn!(
                    sandbox = %name,
                    error = %err,
                    "graceful sandbox stop timed out; falling back to forced stop"
                );
                self.send_stop_state(&path, true).await
            }
            Err(err) => Err(err),
        }
    }

    pub async fn delete(&self, name: &str) -> Result<(), LxcError> {
        if self.status(name).await? == SandboxState::Missing {
            return Ok(());
        }
        let path = format!("/1.0/instances/{}", encode_uri_component(name));
        let state_path = format!("{path}/state");
        self.send_stop_state(&state_path, true).await?;
        let delete = || {
            self.client.async_operation::<Value>(
                Method::DELETE,
                &path,
                LxcRequestOptions::default(),
                None,
            )
        };
        let mut result = delete().await;
        if matches!(&result, Err(LxcError::Api { message, .. })
            if message.to_ascii_lowercase().contains("instance is running"))
        {
            self.send_stop_state(&state_path, true).await?;
            result = delete().await;
        }
        match result {
            Ok(_) => Ok(()),
            Err(err) if err.is_not_found() => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub async fn allocate_port(&self, used_ports: &[u16]) -> Result<u16, LxcError> {
        let mut used: HashSet<u16> = used_ports.iter().copied().collect();
        let existing = self.list(None).await?;
        for sandbox in existing {
            if let Some(port) = sandbox.core_port {
                used.insert(port);
            }
        }

        for port in PORT_MIN..=PORT_MAX {
            if used.contains(&port) {
                continue;
            }
            if can_bind_loopback_port(port).await {
                return Ok(port);
            }
        }

        Err(LxcError::NoFreePort {
            min: PORT_MIN,
            max: PORT_MAX,
        })
    }
}
