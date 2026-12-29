use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use http::Method;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;

use crate::client::{LxcClient, LxcRequestOptions, RequestBody, encode_uri_component};
use crate::error::LxcError;
use crate::types::{
    BoxFuture, CreateSandboxOptions, ExecOptions, ExecOutcome, HostHealth, LxcBackendKind,
    SandboxBootstrap, SandboxDriver, SandboxState, SandboxSummary,
};

pub const PORT_MIN: u16 = 20_000;
pub const PORT_MAX: u16 = 29_999;
pub const CORE_PORT_INTERNAL: u16 = 9840;
pub const CORE_ENV_PATH: &str = "/etc/cloudroom/core.env";

const CORE_ENV_MODE: &str = "0640";
const DEFAULT_PIDS_LIMIT: &str = "8192";
const START_TIMEOUT_SECONDS: u64 = 30;
const STOP_TIMEOUT_SECONDS: u64 = 30;
const EXEC_DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Deserialize)]
struct LxcServerInfo {
    #[serde(default)]
    environment: Option<LxcServerEnvironment>,
}

#[derive(Debug, Deserialize)]
struct LxcServerEnvironment {
    #[serde(default)]
    os_name: Option<String>,
    #[serde(default)]
    os_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LxcResources {
    #[serde(default)]
    cpu: Option<LxcCpuResources>,
    #[serde(default)]
    memory: Option<LxcMemoryResources>,
    #[serde(default)]
    storage: Option<LxcStorageResources>,
}

#[derive(Debug, Deserialize)]
struct LxcCpuResources {
    #[serde(default)]
    total: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct LxcMemoryResources {
    #[serde(default)]
    used: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LxcStorageResources {
    #[serde(default)]
    disks: Vec<LxcDiskResource>,
}

#[derive(Debug, Deserialize)]
struct LxcDiskResource {
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LxcStoragePoolResources {
    #[serde(default)]
    space: Option<LxcStorageSpace>,
}

#[derive(Debug, Deserialize)]
struct LxcStorageSpace {
    #[serde(default)]
    used: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LxcInstance {
    name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    config: Option<BTreeMap<String, String>>,
    #[serde(default)]
    expanded_config: Option<BTreeMap<String, String>>,
    #[serde(default)]
    devices: Option<BTreeMap<String, BTreeMap<String, String>>>,
    #[serde(default)]
    expanded_devices: Option<BTreeMap<String, BTreeMap<String, String>>>,
}

#[derive(Debug, Deserialize)]
struct LxcExecMetadata {
    #[serde(rename = "return", default)]
    return_code: Option<i32>,
    #[serde(default)]
    output: BTreeMap<String, String>,
}

/// Validates a Cloudroom sandbox name against `^room-[a-z0-9-]{1,57}$`.
pub fn validate_sandbox_name(name: &str) -> Result<(), LxcError> {
    let Some(suffix) = name.strip_prefix("room-") else {
        return Err(LxcError::InvalidInput(format!(
            "Invalid sandbox name \"{name}\": must match ^room-[a-z0-9-]{{1,57}}$"
        )));
    };
    if suffix.is_empty()
        || suffix.len() > 57
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(LxcError::InvalidInput(format!(
            "Invalid sandbox name \"{name}\": must match ^room-[a-z0-9-]{{1,57}}$"
        )));
    }
    Ok(())
}

fn validate_remote_path(remote_path: &str) -> Result<(), LxcError> {
    if !remote_path.starts_with('/') || remote_path.contains('\0') {
        return Err(LxcError::InvalidInput(format!(
            "Invalid remote path \"{remote_path}\": must be an absolute path without null bytes."
        )));
    }
    Ok(())
}

fn is_valid_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_safe_env_value(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'.' | b'/' | b':' | b'@' | b'+' | b'=' | b',' | b'-'
                )
        })
}

/// Serialize key/value pairs for `/etc/cloudroom/core.env`.
/// Validates keys against `[A-Za-z_][A-Za-z0-9_]*` and rejects `\r`, `\n`, or `\0` in values.
pub fn serialize_env_file(env: &BTreeMap<String, String>) -> Result<String, LxcError> {
    let mut lines = Vec::with_capacity(env.len());
    for (key, value) in env {
        if !is_valid_env_key(key) {
            return Err(LxcError::InvalidInput(format!(
                "Invalid environment variable name: \"{key}\""
            )));
        }
        if value.contains('\n') || value.contains('\r') || value.contains('\0') {
            return Err(LxcError::InvalidInput(format!(
                "Environment variable \"{key}\" must not contain newlines or null bytes."
            )));
        }
        if is_safe_env_value(value) {
            lines.push(format!("{key}={value}"));
        } else {
            let mut escaped = String::with_capacity(value.len());
            for ch in value.chars() {
                match ch {
                    '\\' | '"' | '$' | '`' => {
                        escaped.push('\\');
                        escaped.push(ch);
                    }
                    _ => escaped.push(ch),
                }
            }
            lines.push(format!("{key}=\"{escaped}\""));
        }
    }
    if lines.is_empty() {
        Ok(String::new())
    } else {
        let mut out = lines.join("\n");
        out.push('\n');
        Ok(out)
    }
}

fn map_state(status: Option<&str>) -> SandboxState {
    if status.is_some_and(|s| s.eq_ignore_ascii_case("running")) {
        SandboxState::Running
    } else {
        SandboxState::Stopped
    }
}

fn config_value<'a>(instance: &'a LxcInstance, key: &str) -> Option<&'a str> {
    instance
        .config
        .as_ref()
        .and_then(|c| c.get(key))
        .or_else(|| instance.expanded_config.as_ref().and_then(|c| c.get(key)))
        .map(String::as_str)
}

fn device_value<'a>(instance: &'a LxcInstance, device: &str, key: &str) -> Option<&'a str> {
    instance
        .devices
        .as_ref()
        .and_then(|d| d.get(device))
        .and_then(|props| props.get(key))
        .or_else(|| {
            instance
                .expanded_devices
                .as_ref()
                .and_then(|d| d.get(device))
                .and_then(|props| props.get(key))
        })
        .map(String::as_str)
}

fn extract_core_port(instance: &LxcInstance) -> Option<u16> {
    if let Some(raw) = config_value(instance, "user.cloudroom.port")
        && let Ok(port) = raw.parse::<u16>()
        && port >= 1
    {
        return Some(port);
    }

    if let Some(listen) = device_value(instance, "core-api", "listen")
        && let Some(raw_port) = listen.strip_prefix("tcp:127.0.0.1:")
        && let Ok(port) = raw_port.parse::<u16>()
        && port >= 1
    {
        return Some(port);
    }

    None
}

fn is_cloudroom_sandbox(instance: &LxcInstance) -> bool {
    config_value(instance, "user.cloudroom.sandbox") == Some("true")
}

fn has_gpu_device(instance: &LxcInstance) -> bool {
    device_value(instance, "gpu", "type") == Some("gpu")
}

fn resolve_exec_log_path(sandbox_name: &str, raw_path: &str) -> Option<String> {
    if raw_path.contains('\0') || raw_path.contains('\\') {
        return None;
    }
    let encoded_name = encode_uri_component(sandbox_name);
    let base_prefix = format!("/1.0/instances/{encoded_name}/logs/exec-output/");
    let raw_prefix = format!("/1.0/instances/{sandbox_name}/logs/exec-output/");

    let normalized = if raw_path.starts_with('/') {
        raw_path.to_owned()
    } else {
        format!("{base_prefix}{}", encode_uri_component(raw_path))
    };

    let suffix = normalized
        .strip_prefix(&base_prefix)
        .or_else(|| normalized.strip_prefix(&raw_prefix))?;

    if suffix.is_empty() || suffix.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }

    Some(normalized)
}

async fn read_proc_loadavg() -> f64 {
    let Ok(content) = tokio::fs::read_to_string("/proc/loadavg").await else {
        return 0.0;
    };
    let Some(first) = content.split_whitespace().next() else {
        return 0.0;
    };
    let Ok(val) = first.parse::<f64>() else {
        return 0.0;
    };
    (val * 1000.0).round() / 1000.0
}

async fn read_proc_meminfo() -> (u64, u64) {
    let Ok(content) = tokio::fs::read_to_string("/proc/meminfo").await else {
        return (0, 0);
    };
    let mut total_kib = 0u64;
    let mut available_kib = 0u64;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kib = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available_kib = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    let total = total_kib.saturating_mul(1024);
    let avail = available_kib.saturating_mul(1024);
    (total.saturating_sub(avail), total)
}

async fn can_bind_loopback_port(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).await.is_ok()
}

/// LXD/Incus Unix-socket sandbox driver implementing [`SandboxDriver`].
#[derive(Debug, Clone)]
pub struct LxcSandboxDriver {
    client: LxcClient,
}

impl LxcSandboxDriver {
    #[must_use]
    pub fn auto() -> Self {
        Self {
            client: LxcClient::auto(),
        }
    }

    #[must_use]
    pub fn new(socket_path: impl Into<String>, backend: LxcBackendKind) -> Self {
        Self {
            client: LxcClient::new(socket_path, backend),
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

    async fn inspect(&self, name: &str) -> Result<Option<LxcInstance>, LxcError> {
        validate_sandbox_name(name)?;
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

    async fn read_and_ignore_missing(&self, log_path: &str) -> Result<String, LxcError> {
        let res = self
            .client
            .request(Method::GET, log_path, LxcRequestOptions::default())
            .await?;
        if res.status == 404 {
            return Ok(String::new());
        }
        self.client
            .ensure_raw_ok(&res, &format!("Read exec output {log_path}"))?;
        Ok(String::from_utf8_lossy(&res.body).into_owned())
    }

    async fn query_storage_space(&self, resources: Option<&LxcResources>) -> (u64, u64) {
        if let Ok(Some(pool_res)) = self
            .client
            .sync::<LxcStoragePoolResources>(
                Method::GET,
                "/1.0/storage-pools/default/resources",
                LxcRequestOptions::default(),
            )
            .await
            && let Some(space) = pool_res.space
            && let Some(total) = space.total
        {
            let used = space.used.unwrap_or(0);
            return (total.saturating_sub(used), total);
        }

        let total = resources
            .and_then(|r| r.storage.as_ref())
            .map(|s| {
                s.disks
                    .iter()
                    .filter_map(|d| d.size)
                    .fold(0u64, u64::saturating_add)
            })
            .unwrap_or(0);
        (0, total)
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

impl SandboxDriver for LxcSandboxDriver {
    fn backend(&self) -> LxcBackendKind {
        self.client.backend()
    }

    fn socket_path(&self) -> &str {
        self.client.socket_path()
    }

    fn health(&self) -> BoxFuture<'_, Result<HostHealth, LxcError>> {
        Box::pin(async move {
            let server_info = self
                .client
                .sync::<LxcServerInfo>(Method::GET, "/1.0", LxcRequestOptions::default())
                .await?;

            let resources = self
                .client
                .sync::<LxcResources>(Method::GET, "/1.0/resources", LxcRequestOptions::default())
                .await
                .ok()
                .flatten();

            let sandboxes = self.list(None).await?;

            let os_parts: Vec<&str> = server_info
                .as_ref()
                .and_then(|info| info.environment.as_ref())
                .map(|env| {
                    [env.os_name.as_deref(), env.os_version.as_deref()]
                        .into_iter()
                        .flatten()
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let os = if os_parts.is_empty() {
                std::env::consts::OS.to_owned()
            } else {
                os_parts.join(" ")
            };

            let cpu_count = resources
                .as_ref()
                .and_then(|r| r.cpu.as_ref())
                .and_then(|c| c.total)
                .filter(|&n| n > 0)
                .unwrap_or_else(|| {
                    std::thread::available_parallelism()
                        .map(|n| n.get() as u32)
                        .unwrap_or(1)
                });
            let cpu_load = read_proc_loadavg().await;

            let (fallback_used, fallback_total) = read_proc_meminfo().await;
            let memory_total_bytes = resources
                .as_ref()
                .and_then(|r| r.memory.as_ref())
                .and_then(|m| m.total)
                .filter(|&n| n > 0)
                .unwrap_or(fallback_total);
            let memory_used_bytes = resources
                .as_ref()
                .and_then(|r| r.memory.as_ref())
                .and_then(|m| m.used)
                .unwrap_or(fallback_used);

            let (disk_available_bytes, disk_total_bytes) =
                self.query_storage_space(resources.as_ref()).await;

            let running = sandboxes
                .iter()
                .filter(|s| s.status == SandboxState::Running)
                .count();

            Ok(HostHealth {
                ok: true,
                backend: self.backend(),
                socket_path: self.socket_path().to_owned(),
                os,
                cpu_count,
                cpu_load,
                memory_used_bytes,
                memory_total_bytes,
                disk_available_bytes,
                disk_total_bytes,
                running,
                sandboxes: sandboxes.len(),
            })
        })
    }

    fn list(&self, prefix: Option<&str>) -> BoxFuture<'_, Result<Vec<SandboxSummary>, LxcError>> {
        let prefix = prefix.map(ToOwned::to_owned);
        Box::pin(async move {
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
                .filter(|inst| {
                    prefix
                        .as_deref()
                        .is_none_or(|p| inst.name.starts_with(p))
                })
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
        })
    }

    fn status(&self, name: &str) -> BoxFuture<'_, Result<SandboxState, LxcError>> {
        let name = name.to_owned();
        Box::pin(async move {
            Ok(match self.inspect(&name).await? {
                Some(instance) => map_state(instance.status.as_deref()),
                None => SandboxState::Missing,
            })
        })
    }

    fn get_core_port(&self, name: &str) -> BoxFuture<'_, Result<Option<u16>, LxcError>> {
        let name = name.to_owned();
        Box::pin(async move {
            Ok(self
                .inspect(&name)
                .await?
                .and_then(|instance| extract_core_port(&instance)))
        })
    }

    fn create(
        &self,
        name: &str,
        options: CreateSandboxOptions,
    ) -> BoxFuture<'_, Result<(String, u16), LxcError>> {
        let name = name.to_owned();
        Box::pin(async move {
            validate_sandbox_name(&name)?;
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

            // Pre-validate and serialize core.env before cloning so failures leave no orphan.
            let serialized_env = match options.bootstrap {
                SandboxBootstrap::Thread(env) => Some(serialize_env_file(&env)?),
                SandboxBootstrap::Spare => None,
            };

            let mut config = Map::new();
            for (raw_key, value) in options.labels {
                let key = if raw_key.starts_with("user.cloudroom.") {
                    raw_key
                } else {
                    format!("user.cloudroom.{raw_key}")
                };
                config.insert(key, Value::String(value));
            }

            if let Some(mem) = options.memory_limit.filter(|s| !s.is_empty()) {
                config.insert("limits.memory".to_owned(), Value::String(mem));
            }
            if let Some(cpu) = options.cpu_limit.filter(|s| !s.is_empty()) {
                config.insert("limits.cpu".to_owned(), Value::String(cpu));
            }

            // Apply mandatory safety and identity keys last so labels cannot override them.
            config.insert(
                "security.privileged".to_owned(),
                Value::String("false".to_owned()),
            );
            config.insert(
                "security.nesting".to_owned(),
                Value::String("true".to_owned()),
            );
            let pids_limit = options
                .pids_limit
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| DEFAULT_PIDS_LIMIT.to_owned());
            config.insert("limits.processes".to_owned(), Value::String(pids_limit));
            config.insert(
                "user.cloudroom.sandbox".to_owned(),
                Value::String("true".to_owned()),
            );
            config.insert(
                "user.cloudroom.port".to_owned(),
                Value::String(options.core_port.to_string()),
            );

            let mut devices = Map::new();
            devices.insert(
                "core-api".to_owned(),
                json!({
                    "type": "proxy",
                    "listen": format!("tcp:127.0.0.1:{}", options.core_port),
                    "connect": format!("tcp:127.0.0.1:{CORE_PORT_INTERNAL}"),
                }),
            );
            if let Some(cb_port) = options.callback_port.filter(|&p| p > 0) {
                devices.insert(
                    "core-callback".to_owned(),
                    json!({
                        "type": "proxy",
                        "bind": "instance",
                        "listen": format!("tcp:127.0.0.1:{cb_port}"),
                        "connect": format!("tcp:127.0.0.1:{cb_port}"),
                    }),
                );
            }
            if options.attach_gpu {
                devices.insert("gpu".to_owned(), json!({ "type": "gpu" }));
            }
            if let Some(pool) = options.storage_pool.filter(|s| !s.is_empty()) {
                devices.insert(
                    "root".to_owned(),
                    json!({
                        "path": "/",
                        "type": "disk",
                        "pool": pool,
                    }),
                );
            }

            let mut body = Map::new();
            body.insert("name".to_owned(), Value::String(name.clone()));
            body.insert("type".to_owned(), Value::String("container".to_owned()));
            body.insert(
                "source".to_owned(),
                json!({
                    "type": "copy",
                    "source": options.template,
                    "instance_only": true,
                }),
            );
            body.insert("config".to_owned(), Value::Object(config));
            body.insert("devices".to_owned(), Value::Object(devices));
            if !options.profiles.is_empty() {
                body.insert("profiles".to_owned(), json!(options.profiles));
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

            let init_result = async {
                if let Some(env) = serialized_env {
                    self.push_file(
                        &name,
                        CORE_ENV_PATH,
                        env.into_bytes(),
                        Some(CORE_ENV_MODE),
                        Some(0),
                        Some(0),
                    )
                    .await?;
                } else {
                    match self.pull_file(&name, CORE_ENV_PATH).await {
                        Err(err) if err.is_not_found() => {}
                        Err(err) => return Err(err),
                        Ok(_) => return Err(LxcError::InvalidInput(
                            "Spare template already contains per-thread Core settings".to_owned(),
                        )),
                    }
                }
                self.start(&name).await
            }
            .await;

            if let Err(err) = init_result {
                if let Err(cleanup_err) = self.delete(&name).await {
                    tracing::warn!(
                        sandbox = %name,
                        error = %cleanup_err,
                        "Best-effort sandbox rollback delete failed"
                    );
                }
                return Err(err);
            }

            Ok((name, options.core_port))
        })
    }

    fn start(&self, name: &str) -> BoxFuture<'_, Result<(), LxcError>> {
        let name = name.to_owned();
        Box::pin(async move {
            validate_sandbox_name(&name)?;
            let path = format!("/1.0/instances/{}/state", encode_uri_component(&name));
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
        })
    }

    fn stop(&self, name: &str, force: bool) -> BoxFuture<'_, Result<(), LxcError>> {
        let name = name.to_owned();
        Box::pin(async move {
            validate_sandbox_name(&name)?;
            let path = format!("/1.0/instances/{}/state", encode_uri_component(&name));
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
        })
    }

    fn delete(&self, name: &str) -> BoxFuture<'_, Result<(), LxcError>> {
        let name = name.to_owned();
        Box::pin(async move {
            let current = self.status(&name).await?;
            if current == SandboxState::Missing {
                return Ok(());
            }
            if current == SandboxState::Running {
                self.stop(&name, true).await?;
            }
            let path = format!("/1.0/instances/{}", encode_uri_component(&name));
            match self
                .client
                .async_operation::<Value>(Method::DELETE, &path, LxcRequestOptions::default(), None)
                .await
            {
                Ok(_) => Ok(()),
                Err(err) if err.is_not_found() => Ok(()),
                Err(err) => Err(err),
            }
        })
    }

    fn exec(
        &self,
        name: &str,
        command: Vec<String>,
        options: ExecOptions,
    ) -> BoxFuture<'_, Result<ExecOutcome, LxcError>> {
        let name = name.to_owned();
        Box::pin(async move {
            validate_sandbox_name(&name)?;
            if command.is_empty() {
                return Err(LxcError::InvalidInput(
                    "exec command must not be empty.".to_owned(),
                ));
            }

            let timeout = Duration::from_millis(options.timeout_ms.unwrap_or(EXEC_DEFAULT_TIMEOUT_MS));
            let mut body = Map::new();
            body.insert("command".to_owned(), json!(command));
            body.insert("record-output".to_owned(), Value::Bool(true));
            body.insert("wait-for-websocket".to_owned(), Value::Bool(false));
            if !options.env.is_empty() {
                body.insert("environment".to_owned(), json!(options.env));
            }
            if let Some(cwd) = options.cwd.filter(|s| !s.is_empty()) {
                body.insert("cwd".to_owned(), Value::String(cwd));
            }
            if let Some(user) = options.user {
                body.insert("user".to_owned(), json!(user));
            }

            let path = format!("/1.0/instances/{}/exec", encode_uri_component(&name));
            let op = match self
                .client
                .async_operation::<LxcExecMetadata>(
                    Method::POST,
                    &path,
                    LxcRequestOptions {
                        body: RequestBody::Json(Value::Object(body)),
                        ..Default::default()
                    },
                    Some(timeout),
                )
                .await
            {
                Ok(op) => op,
                Err(err) if err.is_timeout() => {
                    return Ok(ExecOutcome::TimedOut);
                }
                Err(err) => return Err(err),
            };

            let exit_code = op.metadata.as_ref().and_then(|m| m.return_code);
            let stdout_path = op
                .metadata
                .as_ref()
                .and_then(|m| m.output.get("1"))
                .and_then(|raw| resolve_exec_log_path(&name, raw));
            let stderr_path = op
                .metadata
                .as_ref()
                .and_then(|m| m.output.get("2"))
                .and_then(|raw| resolve_exec_log_path(&name, raw));

            let read_result = async {
                let stdout = match stdout_path.as_deref() {
                    Some(p) => self.read_and_ignore_missing(p).await?,
                    None => String::new(),
                };
                let stderr = match stderr_path.as_deref() {
                    Some(p) => self.read_and_ignore_missing(p).await?,
                    None => String::new(),
                };
                Ok::<(String, String), LxcError>((stdout, stderr))
            }
            .await;

            // Best-effort cleanup of recorded exec logs even if reading failed.
            if let Some(p) = stdout_path.as_deref() {
                let _ = self
                    .client
                    .request(Method::DELETE, p, LxcRequestOptions::default())
                    .await;
            }
            if let Some(p) = stderr_path.as_deref() {
                let _ = self
                    .client
                    .request(Method::DELETE, p, LxcRequestOptions::default())
                    .await;
            }

            let (stdout, stderr) = read_result?;
            Ok(ExecOutcome::Exited {
                exit_code,
                stdout,
                stderr,
            })
        })
    }

    fn push_file(
        &self,
        name: &str,
        remote_path: &str,
        content: Vec<u8>,
        mode: Option<&str>,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> BoxFuture<'_, Result<(), LxcError>> {
        let name = name.to_owned();
        let remote_path = remote_path.to_owned();
        let mode = mode.unwrap_or("0640").to_owned();
        let uid = uid.unwrap_or(0);
        let gid = gid.unwrap_or(0);
        Box::pin(async move {
            validate_sandbox_name(&name)?;
            validate_remote_path(&remote_path)?;
            let headers = self.client.file_headers(&mode, uid, gid, "file");
            let path = format!(
                "/1.0/instances/{}/files?path={}",
                encode_uri_component(&name),
                encode_uri_component(&remote_path)
            );
            let res = self
                .client
                .request(
                    Method::POST,
                    &path,
                    LxcRequestOptions {
                        body: RequestBody::Raw(content),
                        headers,
                        ..Default::default()
                    },
                )
                .await?;
            self.client
                .ensure_raw_ok(&res, &format!("Push file {remote_path}"))?;
            Ok(())
        })
    }

    fn pull_file(&self, name: &str, remote_path: &str) -> BoxFuture<'_, Result<Vec<u8>, LxcError>> {
        let name = name.to_owned();
        let remote_path = remote_path.to_owned();
        Box::pin(async move {
            validate_sandbox_name(&name)?;
            validate_remote_path(&remote_path)?;
            let path = format!(
                "/1.0/instances/{}/files?path={}",
                encode_uri_component(&name),
                encode_uri_component(&remote_path)
            );
            let res = self
                .client
                .request(Method::GET, &path, LxcRequestOptions::default())
                .await?;
            self.client
                .ensure_raw_ok(&res, &format!("Pull file {remote_path}"))?;
            Ok(res.body)
        })
    }

    fn allocate_port(&self, used_ports: &[u16]) -> BoxFuture<'_, Result<u16, LxcError>> {
        let mut used: HashSet<u16> = used_ports.iter().copied().collect();
        Box::pin(async move {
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
        })
    }
}
