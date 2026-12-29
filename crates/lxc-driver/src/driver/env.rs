use std::collections::BTreeMap;

use serde::Deserialize;

use crate::error::LxcError;
use crate::types::SandboxState;

#[derive(Debug, Deserialize)]
pub(super) struct LxcInstance {
    pub name: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub config: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub expanded_config: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub devices: Option<BTreeMap<String, BTreeMap<String, String>>>,
    #[serde(default)]
    pub expanded_devices: Option<BTreeMap<String, BTreeMap<String, String>>>,
}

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

pub(super) fn validate_remote_path(remote_path: &str) -> Result<(), LxcError> {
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

pub(super) fn map_state(status: Option<&str>) -> SandboxState {
    if status.is_some_and(|s| s.eq_ignore_ascii_case("running")) {
        SandboxState::Running
    } else {
        SandboxState::Stopped
    }
}

pub(super) fn config_value<'a>(instance: &'a LxcInstance, key: &str) -> Option<&'a str> {
    instance
        .config
        .as_ref()
        .and_then(|c| c.get(key))
        .or_else(|| instance.expanded_config.as_ref().and_then(|c| c.get(key)))
        .map(String::as_str)
}

pub(super) fn device_value<'a>(
    instance: &'a LxcInstance,
    device: &str,
    key: &str,
) -> Option<&'a str> {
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

pub(super) fn extract_core_port(instance: &LxcInstance) -> Option<u16> {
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

pub(super) fn is_cloudroom_sandbox(instance: &LxcInstance) -> bool {
    config_value(instance, "user.cloudroom.sandbox") == Some("true")
}

pub(super) fn has_gpu_device(instance: &LxcInstance) -> bool {
    device_value(instance, "gpu", "type") == Some("gpu")
}
