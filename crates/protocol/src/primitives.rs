use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

pub const SANDBOX_PORT_MIN: u16 = 20_000;
pub const SANDBOX_PORT_MAX: u16 = 29_999;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StateError {
    #[error("illegal transition from {from} to {to}")]
    IllegalTransition {
        from: &'static str,
        to: &'static str,
    },
    #[error("invalid value for {field}: {reason}")]
    InvalidValue { field: &'static str, reason: String },
    #[error("failed to decode SATS-JSON for {ty}: {reason}")]
    Decode { ty: &'static str, reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u16", into = "u16")]
pub struct SandboxPort(u16);

impl SandboxPort {
    pub fn new(port: u16) -> Result<Self, StateError> {
        if (SANDBOX_PORT_MIN..=SANDBOX_PORT_MAX).contains(&port) {
            Ok(Self(port))
        } else {
            Err(StateError::InvalidValue {
                field: "core_port",
                reason: format!("must be in {SANDBOX_PORT_MIN}..={SANDBOX_PORT_MAX}, got {port}"),
            })
        }
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }
}

impl TryFrom<u16> for SandboxPort {
    type Error = StateError;
    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SandboxPort> for u16 {
    fn from(value: SandboxPort) -> Self {
        value.0
    }
}

pub fn validate_non_empty(field: &'static str, value: &str) -> Result<(), StateError> {
    if value.trim().is_empty() {
        return Err(StateError::InvalidValue {
            field,
            reason: "must not be empty".to_owned(),
        });
    }
    Ok(())
}

pub fn validate_env_key(key: &str) -> Result<(), StateError> {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return Err(StateError::InvalidValue {
            field: "env_key",
            reason: "must not be empty".to_owned(),
        });
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(StateError::InvalidValue {
            field: "env_key",
            reason: format!("invalid key {key:?}: must start with ASCII letter or '_'"),
        });
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(StateError::InvalidValue {
            field: "env_key",
            reason: format!("invalid key {key:?}: only ASCII alphanumeric and '_' allowed"),
        });
    }
    Ok(())
}

pub fn validate_env_value(value: &str) -> Result<(), StateError> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(StateError::InvalidValue {
            field: "env_value",
            reason: "must not contain CR, LF, or NUL".to_owned(),
        });
    }
    Ok(())
}

pub fn validate_json_value(field: &'static str, raw: &str) -> Result<(), StateError> {
    serde_json::from_str::<Value>(raw).map_err(|e| StateError::InvalidValue {
        field,
        reason: format!("invalid JSON: {e}"),
    })?;
    Ok(())
}

pub fn validate_json_object(field: &'static str, raw: &str) -> Result<(), StateError> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| StateError::InvalidValue {
        field,
        reason: format!("invalid JSON: {e}"),
    })?;
    if !parsed.is_object() {
        return Err(StateError::InvalidValue {
            field,
            reason: "must be a JSON object".to_owned(),
        });
    }
    Ok(())
}

pub fn sats_opt<T: Serialize>(value: Option<T>) -> Value {
    match value {
        Some(v) => json!({ "some": v }),
        None => json!({ "none": [] }),
    }
}

pub fn parse_sats_opt(value: &Value) -> Option<&Value> {
    match value {
        Value::Null => None,
        Value::Array(pair) if pair.len() == 2 => match pair[0].as_u64() {
            Some(0) => Some(&pair[1]),
            Some(1) => None,
            _ => Some(value),
        },
        Value::Object(map) => {
            if let Some(inner) = map.get("some") {
                Some(inner)
            } else if map.contains_key("none") {
                None
            } else {
                Some(value)
            }
        }
        other => Some(other),
    }
}

pub(super) fn extract_sats_field_str(container: &Value, name: &str) -> Option<String> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_str).map(ToOwned::to_owned);
    }
    if let Some(arr) = container.as_array() {
        return arr.first().and_then(Value::as_str).map(ToOwned::to_owned);
    }
    container.as_str().map(ToOwned::to_owned)
}

pub(super) fn extract_sats_field_u64(container: &Value, name: &str) -> Option<u64> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_u64);
    }
    if let Some(arr) = container.as_array() {
        return arr.first().and_then(Value::as_u64);
    }
    container.as_u64()
}

pub(super) fn extract_sats_field_bool(container: &Value, name: &str) -> Option<bool> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_bool);
    }
    if let Some(arr) = container.as_array() {
        return arr.get(1).and_then(Value::as_bool);
    }
    container.as_bool()
}

pub(super) fn extract_sats_field_i64(container: &Value, name: &str) -> Option<i64> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_i64);
    }
    if let Some(arr) = container.as_array() {
        return arr.get(1).and_then(Value::as_i64);
    }
    container.as_i64()
}
