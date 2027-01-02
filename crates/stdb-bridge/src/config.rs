use cloudroom_host_state::{random_hex_32 as gen_random_hex_32, read_template_state};
use cloudroom_selfhost_protocol::constants::{
    DEFAULT_BRIDGE_PORT, DEFAULT_MACHINE_GATE_PORT as PROTOCOL_MACHINE_GATE_PORT,
    SANDBOX_PROFILE_NAME,
};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_LISTEN_HOST: &str = "127.0.0.1";
pub const DEFAULT_LISTEN_PORT: u16 = DEFAULT_BRIDGE_PORT;
pub const DEFAULT_CORE_CALLBACK_URL: &str = "http://127.0.0.1:9860/api/core";
pub const DEFAULT_ACCOUNT_EMAIL: &str = "selfhost@local.invalid";
pub const DEFAULT_SANDBOX_PROFILE: &str = SANDBOX_PROFILE_NAME;
pub const DEFAULT_TEMPLATE_STATE_FILE: &str = "/var/lib/cloudroom-selfupdate/template-state.json";
pub const DEFAULT_SANDBOX_MEMORY_LIMIT: &str = "8GiB";
pub const DEFAULT_SANDBOX_CPU_LIMIT: &str = "4";
pub const DEFAULT_SANDBOX_PIDS_LIMIT: &str = "8192";
pub const DEFAULT_SANDBOX_IDLE_SLEEP_SECS: u64 = 1800;
pub const DEFAULT_SANDBOX_MAX_RUNNING: usize = 6;
pub const DEFAULT_SANDBOX_REAPER_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_CORE_READY_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_SPACETIMEDB_URL: &str = "http://127.0.0.1:3000";
pub const DEFAULT_SPACETIMEDB_DB: &str = "cloudroom";
pub const DEFAULT_GUI_URL: &str = "http://127.0.0.1:39886";
pub const DEFAULT_GUI_DATA_DIR: &str = "/var/lib/cloudroom-gui";
pub const DEFAULT_MACHINE_GATE_PORT: u16 = PROTOCOL_MACHINE_GATE_PORT;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid port value: {0}")]
    InvalidPort(String),
    #[error("invalid {key} value {value:?}: expected {expected}")]
    InvalidEnv {
        key: &'static str,
        value: String,
        expected: &'static str,
    },
    #[error("invalid persisted control plane config in {path}: {reason}")]
    InvalidPersisted { path: PathBuf, reason: String },
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("random generation failed")]
    Random,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedIdentity {
    account_id: String,
    account_email: String,
    desktop_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapAuthPolicy {
    OpenLocalOnly,
    RequireToken(String),
}

impl BootstrapAuthPolicy {
    pub fn from_env(raw: Option<String>) -> Self {
        match raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) {
            Some(token) => Self::RequireToken(token),
            None => Self::OpenLocalOnly,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub listen_host: String,
    pub listen_port: u16,
    pub core_callback_url: String,
    pub website_url: String,
    pub data_dir: PathBuf,
    pub account_id: String,
    pub account_email: String,
    pub desktop_token: String,
    pub bootstrap_auth: BootstrapAuthPolicy,
    pub template_state_path: PathBuf,
    pub sandbox_profiles: Vec<String>,
    pub sandbox_memory_limit: String,
    pub sandbox_cpu_limit: String,
    pub sandbox_pids_limit: String,
    pub sandbox_idle_sleep_secs: u64,
    pub sandbox_max_running: usize,
    pub sandbox_reaper_interval_secs: u64,
    pub core_ready_timeout_secs: u64,
    pub attach_gpu_by_default: bool,
    pub storage_pool: Option<String>,
    pub spacetimedb_url: String,
    pub spacetimedb_db: String,
    pub spacetimedb_token: Option<String>,
    pub gui_url: String,
    pub gui_data_dir: PathBuf,
    pub machine_gate_port: u16,
}

impl BridgeConfig {
    pub fn load_from_env() -> Result<Self, ConfigError> {
        let non_empty = |key: &'static str| -> Result<Option<String>, ConfigError> {
            match std::env::var(key) {
                Ok(value) => {
                    let trimmed = value.trim().to_owned();
                    Ok((!trimmed.is_empty()).then_some(trimmed))
                }
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(std::env::VarError::NotUnicode(_)) => Err(ConfigError::InvalidEnv {
                    key,
                    value: "<non-UTF-8>".to_owned(),
                    expected: "UTF-8 text",
                }),
            }
        };

        let data_dir = match non_empty("CLOUDROOM_CONTROL_PLANE_DATA_DIR")? {
            Some(dir) => PathBuf::from(dir),
            None => default_data_dir(&non_empty)?,
        };

        let listen_host = non_empty("CLOUDROOM_CONTROL_PLANE_HOST")?
            .unwrap_or_else(|| DEFAULT_LISTEN_HOST.to_owned());
        let listen_port = parse_port(
            non_empty("CLOUDROOM_CONTROL_PLANE_PORT")?.as_deref(),
            DEFAULT_LISTEN_PORT,
        )?;
        let core_callback_url = trim_trailing_slashes(
            &non_empty("CLOUDROOM_CONTROL_PLANE_CORE_URL")?
                .unwrap_or_else(|| DEFAULT_CORE_CALLBACK_URL.to_owned()),
        );
        let website_url = trim_trailing_slashes(
            &non_empty("CLOUDROOM_WEBSITE_URL")?
                .unwrap_or_else(|| format!("http://{listen_host}:{listen_port}")),
        );

        let bootstrap_auth =
            BootstrapAuthPolicy::from_env(non_empty("CLOUDROOM_SELFHOST_BOOTSTRAP_TOKEN")?);
        let template_state_path = non_empty("CLOUDROOM_TEMPLATE_STATE_FILE")?
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_TEMPLATE_STATE_FILE));
        let sandbox_profiles = parse_list(
            "CLOUDROOM_SANDBOX_PROFILES",
            non_empty("CLOUDROOM_SANDBOX_PROFILES")?.as_deref(),
            &[DEFAULT_SANDBOX_PROFILE],
        )?;
        let sandbox_memory_limit = non_empty("CLOUDROOM_SANDBOX_MEMORY_LIMIT")?
            .unwrap_or_else(|| DEFAULT_SANDBOX_MEMORY_LIMIT.to_owned());
        let sandbox_cpu_limit = non_empty("CLOUDROOM_SANDBOX_CPU_LIMIT")?
            .unwrap_or_else(|| DEFAULT_SANDBOX_CPU_LIMIT.to_owned());
        let sandbox_pids_limit = non_empty("CLOUDROOM_SANDBOX_PIDS_LIMIT")?
            .unwrap_or_else(|| DEFAULT_SANDBOX_PIDS_LIMIT.to_owned());
        let sandbox_idle_sleep_secs = parse_u64(
            "CLOUDROOM_SANDBOX_IDLE_SLEEP_SECS",
            non_empty("CLOUDROOM_SANDBOX_IDLE_SLEEP_SECS")?.as_deref(),
            DEFAULT_SANDBOX_IDLE_SLEEP_SECS,
        )?;
        let sandbox_max_running = parse_usize(
            "CLOUDROOM_SANDBOX_MAX_RUNNING",
            non_empty("CLOUDROOM_SANDBOX_MAX_RUNNING")?.as_deref(),
            DEFAULT_SANDBOX_MAX_RUNNING,
        )?;
        let sandbox_reaper_interval_secs = parse_u64(
            "CLOUDROOM_SANDBOX_REAPER_INTERVAL_SECS",
            non_empty("CLOUDROOM_SANDBOX_REAPER_INTERVAL_SECS")?.as_deref(),
            DEFAULT_SANDBOX_REAPER_INTERVAL_SECS,
        )?
        .max(10);
        let core_ready_timeout_secs = parse_u64(
            "CLOUDROOM_CORE_READY_TIMEOUT_SECS",
            non_empty("CLOUDROOM_CORE_READY_TIMEOUT_SECS")?.as_deref(),
            DEFAULT_CORE_READY_TIMEOUT_SECS,
        )?;
        let attach_gpu_by_default = parse_bool(
            "CLOUDROOM_SANDBOX_ATTACH_GPU",
            non_empty("CLOUDROOM_SANDBOX_ATTACH_GPU")?.as_deref(),
            false,
        )?;
        let storage_pool = non_empty("CLOUDROOM_SANDBOX_STORAGE_POOL")?;
        let spacetimedb_url = trim_trailing_slashes(
            &non_empty("SPACETIMEDB_URL")?.unwrap_or_else(|| DEFAULT_SPACETIMEDB_URL.to_owned()),
        );
        let spacetimedb_db =
            non_empty("SPACETIMEDB_DB")?.unwrap_or_else(|| DEFAULT_SPACETIMEDB_DB.to_owned());
        let spacetimedb_token = non_empty("SPACETIMEDB_TOKEN")?;
        let gui_url = trim_trailing_slashes(
            &non_empty("CLOUDROOM_GUI_URL")?.unwrap_or_else(|| DEFAULT_GUI_URL.to_owned()),
        );
        let gui_data_dir = non_empty("CLOUDROOM_GUI_DATA_DIR")?
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_GUI_DATA_DIR));
        let machine_gate_port = parse_port_or_zero(
            "CLOUDROOM_MACHINE_GATE_PORT",
            non_empty("CLOUDROOM_MACHINE_GATE_PORT")?.as_deref(),
            DEFAULT_MACHINE_GATE_PORT,
        )?;

        let env_desktop_token = non_empty("CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN")?;
        let identity = load_or_create_identity(
            &data_dir,
            non_empty("CLOUDROOM_CONTROL_PLANE_ACCOUNT_ID")?.as_deref(),
            non_empty("CLOUDROOM_CONTROL_PLANE_ACCOUNT_EMAIL")?.as_deref(),
            env_desktop_token.as_deref(),
        )?;
        let desktop_token = identity.desktop_token;

        Ok(Self {
            listen_host,
            listen_port,
            core_callback_url,
            website_url,
            data_dir,
            account_id: identity.account_id,
            account_email: identity.account_email,
            desktop_token,
            bootstrap_auth,
            template_state_path,
            sandbox_profiles,
            sandbox_memory_limit,
            sandbox_cpu_limit,
            sandbox_pids_limit,
            sandbox_idle_sleep_secs,
            sandbox_max_running,
            sandbox_reaper_interval_secs,
            core_ready_timeout_secs,
            attach_gpu_by_default,
            storage_pool,
            spacetimedb_url,
            spacetimedb_db,
            spacetimedb_token,
            gui_url,
            gui_data_dir,
            machine_gate_port,
        })
    }

    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("control-plane.json")
    }

    pub fn resolve_active_sandbox_template(&self) -> Result<Option<String>, String> {
        Ok(read_template_state(&self.template_state_path)?
            .map(|registry| registry.active_template_name().as_str().to_owned()))
    }
}

pub fn random_hex_32() -> Result<String, ConfigError> {
    gen_random_hex_32().map_err(|_| ConfigError::Random)
}

fn default_data_dir(
    non_empty: &impl Fn(&'static str) -> Result<Option<String>, ConfigError>,
) -> Result<PathBuf, ConfigError> {
    if let Some(xdg) = non_empty("XDG_DATA_HOME")? {
        return Ok(PathBuf::from(xdg).join("cloudroom-selfhost"));
    }
    let home = non_empty("HOME")?.ok_or_else(|| ConfigError::InvalidEnv {
        key: "HOME",
        value: String::new(),
        expected: "a non-empty directory path (or set CLOUDROOM_CONTROL_PLANE_DATA_DIR or XDG_DATA_HOME)",
    })?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("share")
        .join("cloudroom-selfhost"))
}

fn trim_trailing_slashes(s: &str) -> String {
    s.trim_end_matches('/').to_owned()
}

fn parse_port(raw: Option<&str>, fallback: u16) -> Result<u16, ConfigError> {
    let Some(raw) = raw else {
        return Ok(fallback);
    };
    let port: u16 = raw
        .parse()
        .map_err(|_| ConfigError::InvalidPort(raw.to_owned()))?;
    if port == 0 {
        return Err(ConfigError::InvalidPort(raw.to_owned()));
    }
    Ok(port)
}

fn parse_port_or_zero(
    key: &'static str,
    raw: Option<&str>,
    default: u16,
) -> Result<u16, ConfigError> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    raw.parse::<u16>().map_err(|_| ConfigError::InvalidEnv {
        key,
        value: raw.to_owned(),
        expected: "a TCP port between 0 and 65535 (0 disables)",
    })
}

fn parse_bool(key: &'static str, raw: Option<&str>, default: bool) -> Result<bool, ConfigError> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => Err(ConfigError::InvalidEnv {
            key,
            value: raw.to_owned(),
            expected: "1, 0, true, false, yes, or no",
        }),
    }
}

fn parse_u64(key: &'static str, raw: Option<&str>, default: u64) -> Result<u64, ConfigError> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    raw.parse().map_err(|_| ConfigError::InvalidEnv {
        key,
        value: raw.to_owned(),
        expected: "an unsigned 64-bit integer",
    })
}

fn parse_usize(key: &'static str, raw: Option<&str>, default: usize) -> Result<usize, ConfigError> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    raw.parse().map_err(|_| ConfigError::InvalidEnv {
        key,
        value: raw.to_owned(),
        expected: "an unsigned integer that fits in usize",
    })
}

fn parse_list(
    key: &'static str,
    raw: Option<&str>,
    default: &[&str],
) -> Result<Vec<String>, ConfigError> {
    let Some(raw) = raw else {
        return Ok(default.iter().map(|item| (*item).to_owned()).collect());
    };
    raw.split(',')
        .map(str::trim)
        .map(|item| {
            if item.is_empty() {
                Err(ConfigError::InvalidEnv {
                    key,
                    value: raw.to_owned(),
                    expected: "a comma-separated list of non-empty values",
                })
            } else {
                Ok(item.to_owned())
            }
        })
        .collect()
}

fn write_identity_atomic(data_dir: &Path, identity: &PersistedIdentity) -> Result<(), ConfigError> {
    let config_path = data_dir.join("control-plane.json");
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let tmp_path = data_dir.join(format!("control-plane.json.tmp.{suffix}"));
    let mut encoded = serde_json::to_vec_pretty(identity)?;
    encoded.push(b'\n');

    {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|source| ConfigError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.write_all(&encoded).map_err(|source| ConfigError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| ConfigError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        ConfigError::Io {
            path: tmp_path.clone(),
            source,
        }
    })?;
    fs::rename(&tmp_path, &config_path).map_err(|source| {
        let _ = fs::remove_file(&tmp_path);
        ConfigError::Io {
            path: config_path,
            source,
        }
    })
}

fn load_or_create_identity(
    data_dir: &Path,
    env_account_id: Option<&str>,
    env_email: Option<&str>,
    env_desktop_token: Option<&str>,
) -> Result<PersistedIdentity, ConfigError> {
    fs::create_dir_all(data_dir).map_err(|source| ConfigError::Io {
        path: data_dir.to_path_buf(),
        source,
    })?;
    let _ = fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700));

    let config_path = data_dir.join("control-plane.json");
    if config_path.exists() {
        let raw = fs::read_to_string(&config_path).map_err(|source| ConfigError::Io {
            path: config_path.clone(),
            source,
        })?;
        let parsed: PersistedIdentity = serde_json::from_str(&raw)?;
        if parsed.account_id.is_empty()
            || parsed.account_email.is_empty()
            || parsed.desktop_token.len() < 32
        {
            return Err(ConfigError::InvalidPersisted {
                path: config_path,
                reason: "accountId/accountEmail must be non-empty and desktopToken >= 32 chars"
                    .to_owned(),
            });
        }
        let effective = PersistedIdentity {
            account_id: env_account_id
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| parsed.account_id.clone()),
            account_email: env_email
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| parsed.account_email.clone()),
            desktop_token: env_desktop_token
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| parsed.desktop_token.clone()),
        };
        if effective.account_id != parsed.account_id
            || effective.account_email != parsed.account_email
            || effective.desktop_token != parsed.desktop_token
        {
            write_identity_atomic(data_dir, &effective)?;
        }
        return Ok(effective);
    }

    let identity = PersistedIdentity {
        account_id: env_account_id
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string()),
        account_email: env_email
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| DEFAULT_ACCOUNT_EMAIL.to_owned()),
        desktop_token: match env_desktop_token.filter(|s| !s.is_empty()) {
            Some(tok) => tok.to_owned(),
            None => random_hex_32()?,
        },
    };
    write_identity_atomic(data_dir, &identity)?;
    Ok(identity)
}
