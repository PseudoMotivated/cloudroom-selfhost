use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{AutoDeletePolicy, ReaperAction, StateError, validate_env_key, validate_non_empty};

const STALE_ALLOCATING_REAP_MS: i64 = 15 * 60 * 1_000;
const STALE_REMOVING_REAP_MS: i64 = 5 * 60 * 1_000;

#[must_use]
pub fn decide_machine_reaper_action(
    lifecycle: MachineLifecycle,
    container_running: bool,
    idle_ms: i64,
    idle_sleep_ms: Option<i64>,
    auto_delete: AutoDeletePolicy,
) -> ReaperAction {
    let delete_after = auto_delete
        .days()
        .map(|days| days.saturating_mul(86_400_000));
    match lifecycle {
        MachineLifecycle::Removed => ReaperAction::Delete,
        MachineLifecycle::Removing => {
            if !container_running || idle_ms >= STALE_REMOVING_REAP_MS {
                ReaperAction::Delete
            } else {
                ReaperAction::Keep
            }
        }
        MachineLifecycle::Allocating => {
            if idle_ms >= STALE_ALLOCATING_REAP_MS {
                ReaperAction::Delete
            } else {
                ReaperAction::Keep
            }
        }
        MachineLifecycle::Suspended => {
            if delete_after.is_some_and(|threshold| idle_ms >= threshold) {
                ReaperAction::Delete
            } else {
                ReaperAction::Keep
            }
        }
        MachineLifecycle::Running => {
            if delete_after.is_some_and(|threshold| idle_ms >= threshold) {
                return ReaperAction::Delete;
            }
            if container_running && idle_sleep_ms.is_some_and(|threshold| idle_ms >= threshold) {
                return ReaperAction::Sleep;
            }
            ReaperAction::Keep
        }
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MachineLifecycle {
    Allocating,
    Running,
    Suspended,
    Removing,
    Removed,
}

impl MachineLifecycle {
    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        match (self, next) {
            (Self::Allocating, _)
            | (
                Self::Running | Self::Suspended,
                Self::Running | Self::Suspended | Self::Removing | Self::Removed,
            )
            | (Self::Removing, Self::Removing | Self::Removed)
            | (Self::Removed, Self::Removed) => Ok(next),
            _ => Err(StateError::IllegalTransition {
                from: self.as_str(),
                to: next.as_str(),
            }),
        }
    }

    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Allocating => "allocating",
            Self::Running => "running",
            Self::Suspended => "suspended",
            Self::Removing => "removing",
            Self::Removed => "removed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allocating" => Ok(Self::Allocating),
            "running" => Ok(Self::Running),
            "suspended" => Ok(Self::Suspended),
            "removing" => Ok(Self::Removing),
            "removed" => Ok(Self::Removed),
            _ => Err(StateError::InvalidValue {
                field: "machine_lifecycle",
                reason: format!("unknown machine lifecycle {raw:?}"),
            }),
        }
    }

    pub fn to_sats_json(&self) -> Value {
        json!({ (self.as_str()): [] })
    }

    pub fn from_sats_json(value: &Value) -> Result<Self, StateError> {
        if let Some(raw) = value.as_str() {
            return Self::parse(raw);
        }
        if let Some(obj) = value.as_object() {
            for (variant, pascal_case) in [
                (Self::Allocating, "Allocating"),
                (Self::Running, "Running"),
                (Self::Suspended, "Suspended"),
                (Self::Removing, "Removing"),
                (Self::Removed, "Removed"),
            ] {
                if obj.contains_key(variant.as_str()) || obj.contains_key(pascal_case) {
                    return Ok(variant);
                }
            }
        }
        Err(StateError::Decode {
            ty: "MachineLifecycle",
            reason: format!("unexpected encoding {value}"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct AcpAgentId(String);

impl AcpAgentId {
    pub fn new(id: impl Into<String>) -> Result<Self, StateError> {
        Self::try_from(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AcpAgentId {
    type Error = StateError;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        if id == "cursor" {
            return Err(StateError::InvalidValue {
                field: "id",
                reason: "cursor is reserved".to_owned(),
            });
        }
        let mut bytes = id.bytes();
        if id.len() <= 64
            && bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Ok(Self(id));
        }
        Err(StateError::InvalidValue {
            field: "id",
            reason: "must be 1 to 64 characters and match ^[a-z0-9][a-z0-9-]*$".to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomAcpAgentSpec {
    pub id: AcpAgentId,
    pub display_name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub dialect: Option<String>,
    #[serde(default)]
    pub supports_manual_compaction: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl CustomAcpAgentSpec {
    pub fn validate(&self) -> Result<(), StateError> {
        validate_non_empty("display_name", &self.display_name)?;
        validate_non_empty("command", &self.command)?;
        for key in self.env.keys() {
            validate_env_key(key)?;
        }
        if self.cwd.as_deref().is_some_and(|cwd| cwd.contains('\0')) {
            return Err(StateError::InvalidValue {
                field: "cwd",
                reason: "must not contain NUL".to_owned(),
            });
        }
        Ok(())
    }
}
