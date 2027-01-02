mod cron;
mod schedule;

pub use cron::next_cron_delay_secs;
pub use schedule::{compute_next_fire_secs, is_one_shot_loop, parse_delay_secs, parse_iso8601_unix_secs};

use crate::primitives::{
    StateError, extract_sats_field_bool, extract_sats_field_str, extract_sats_field_u64,
    validate_non_empty,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(super) fn invalid(field: &'static str, reason: impl Into<String>) -> StateError {
    StateError::InvalidValue {
        field,
        reason: reason.into(),
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopMode {
    Active(u64),
    Paused(u64),
    ManualOnly,
}

impl LoopMode {
    pub fn from_parts(paused: bool, interval_secs: u64) -> Self {
        if interval_secs == 0 {
            Self::ManualOnly
        } else if paused {
            Self::Paused(interval_secs)
        } else {
            Self::Active(interval_secs)
        }
    }

    pub fn validate(self) -> Result<Self, StateError> {
        match self {
            Self::Active(0) | Self::Paused(0) => Err(StateError::InvalidValue {
                field: "interval_secs",
                reason: "scheduled loop requires interval_secs >= 1 (use ManualOnly otherwise)"
                    .to_owned(),
            }),
            valid => Ok(valid),
        }
    }

    #[must_use]
    pub const fn is_paused(self) -> bool {
        matches!(self, Self::Paused(_))
    }

    #[must_use]
    pub const fn active_interval_secs(self) -> Option<u64> {
        match self {
            Self::Active(secs) if secs > 0 => Some(secs),
            _ => None,
        }
    }

    #[must_use]
    pub const fn interval_secs(self) -> u64 {
        match self {
            Self::Active(secs) | Self::Paused(secs) => secs,
            Self::ManualOnly => 0,
        }
    }

    pub fn to_sats_json(self) -> Value {
        match self {
            Self::Active(secs) => json!({ "active": secs }),
            Self::Paused(secs) => json!({ "paused": secs }),
            Self::ManualOnly => json!({ "manualOnly": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("manualOnly") || obj.contains_key("ManualOnly") {
                return Ok(Self::ManualOnly);
            }
            if let Some(inner) = obj.get("active").or_else(|| obj.get("Active")) {
                let n = extract_sats_field_u64(inner, "interval_secs").unwrap_or(0);
                return Self::Active(n).validate();
            }
            if let Some(inner) = obj.get("paused").or_else(|| obj.get("Paused")) {
                let n = extract_sats_field_u64(inner, "interval_secs").unwrap_or(0);
                return Self::Paused(n).validate();
            }
        }
        Err(StateError::Decode {
            ty: "LoopMode",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchedLoopRun {
    pub request_id: String,
    pub woke_sandbox: bool,
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopRunState {
    Pending,
    Dispatched(DispatchedLoopRun),
    Done(String),
    Skipped(String),
    Failed(String),
}

impl LoopRunState {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dispatched(_) => "dispatched",
            Self::Done(_) => "done",
            Self::Skipped(_) => "skipped",
            Self::Failed(_) => "failed",
        }
    }

    #[must_use]
    pub const fn is_pending(&self) -> bool {
        matches!(self, Self::Pending)
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        match (&self, &next) {
            (Self::Pending, Self::Dispatched(info)) => {
                validate_non_empty("request_id", &info.request_id)?;
                Ok(next)
            }
            (Self::Pending, Self::Skipped(reason)) => {
                validate_non_empty("reason", reason)?;
                Ok(next)
            }
            (Self::Pending, Self::Failed(error)) | (Self::Dispatched(_), Self::Failed(error)) => {
                validate_non_empty("error", error)?;
                Ok(next)
            }
            (Self::Dispatched(_), Self::Done(_)) => Ok(next),
            _ => Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            }),
        }
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Pending => json!({ "pending": [] }),
            Self::Dispatched(info) => json!({
                "dispatched": {
                    "request_id": info.request_id,
                    "woke_sandbox": info.woke_sandbox
                }
            }),
            Self::Done(result_json) => json!({ "done": result_json }),
            Self::Skipped(reason) => json!({ "skipped": reason }),
            Self::Failed(error) => json!({ "failed": error }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("pending") || obj.contains_key("Pending") {
                return Ok(Self::Pending);
            }
            if let Some(inner) = obj.get("dispatched").or_else(|| obj.get("Dispatched")) {
                return Ok(Self::Dispatched(DispatchedLoopRun {
                    request_id: extract_sats_field_str(inner, "request_id").unwrap_or_default(),
                    woke_sandbox: extract_sats_field_bool(inner, "woke_sandbox").unwrap_or(false),
                }));
            }
            if let Some(inner) = obj.get("done").or_else(|| obj.get("Done")) {
                return Ok(Self::Done(
                    extract_sats_field_str(inner, "result_json").unwrap_or_default(),
                ));
            }
            if let Some(inner) = obj.get("skipped").or_else(|| obj.get("Skipped")) {
                return Ok(Self::Skipped(
                    extract_sats_field_str(inner, "reason").unwrap_or_default(),
                ));
            }
            if let Some(inner) = obj.get("failed").or_else(|| obj.get("Failed")) {
                return Ok(Self::Failed(
                    extract_sats_field_str(inner, "error").unwrap_or_default(),
                ));
            }
        }
        Err(StateError::Decode {
            ty: "LoopRunState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopKind {
    Loop,
    Wake,
}

impl LoopKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::Wake => "wake",
        }
    }

    #[must_use]
    pub fn from_opt_str(raw: Option<&str>) -> Self {
        if raw == Some("wake") {
            Self::Wake
        } else {
            Self::Loop
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopOrigin {
    App,
    Agent,
}

impl LoopOrigin {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Agent => "agent",
        }
    }

    #[must_use]
    pub fn from_opt_str(raw: Option<&str>) -> Self {
        if raw == Some("agent") {
            Self::Agent
        } else {
            Self::App
        }
    }
}
