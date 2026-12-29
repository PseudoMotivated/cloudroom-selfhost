mod cloud_commands;

use crate::primitives::{
    StateError, extract_sats_field_i64, extract_sats_field_str, parse_sats_opt, sats_opt,
    validate_non_empty,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use cloud_commands::{CloudCommandKind, CloudCommandState};

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadLifecycleState {
    Pending,
    Starting,
    Active,
    Idle,
    Stopping,
    Error,
    Archived,
    Deleted,
}

impl ThreadLifecycleState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Starting => "starting",
            Self::Active => "active",
            Self::Idle => "idle",
            Self::Stopping => "stopping",
            Self::Error => "error",
            Self::Archived => "archived",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "starting" => Ok(Self::Starting),
            "active" | "running" => Ok(Self::Active),
            "idle" | "waiting" | "open" => Ok(Self::Idle),
            "stopping" => Ok(Self::Stopping),
            "error" | "failed" => Ok(Self::Error),
            "archived" => Ok(Self::Archived),
            "deleted" => Ok(Self::Deleted),
            other => Err(StateError::InvalidValue {
                field: "thread_status",
                reason: format!("unknown thread lifecycle state {other:?}"),
            }),
        }
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        if self == Self::Deleted && next != Self::Deleted {
            return Err(StateError::IllegalTransition {
                from: self.as_str(),
                to: next.as_str(),
            });
        }
        Ok(next)
    }

    pub fn to_sats_json(self) -> Value {
        match self {
            Self::Pending => json!({ "pending": [] }),
            Self::Starting => json!({ "starting": [] }),
            Self::Active => json!({ "active": [] }),
            Self::Idle => json!({ "idle": [] }),
            Self::Stopping => json!({ "stopping": [] }),
            Self::Error => json!({ "error": [] }),
            Self::Archived => json!({ "archived": [] }),
            Self::Deleted => json!({ "deleted": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(s) = v.as_str() {
            return Self::parse(s);
        }
        if let Some(obj) = v.as_object() {
            for (k, alt, variant) in [
                ("pending", "Pending", Self::Pending),
                ("starting", "Starting", Self::Starting),
                ("active", "Active", Self::Active),
                ("idle", "Idle", Self::Idle),
                ("stopping", "Stopping", Self::Stopping),
                ("error", "Error", Self::Error),
                ("archived", "Archived", Self::Archived),
                ("deleted", "Deleted", Self::Deleted),
            ] {
                if obj.contains_key(k) || obj.contains_key(alt) {
                    return Ok(variant);
                }
            }
        }
        Err(StateError::Decode {
            ty: "ThreadLifecycleState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnvironmentLifecycle {
    Provisioning,
    Ready(String),
    Parked(String),
    TearingDown,
    Failed(String),
    Removed,
}

impl EnvironmentLifecycle {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Provisioning => "provisioning",
            Self::Ready(_) => "ready",
            Self::Parked(_) => "parked",
            Self::TearingDown => "tearing_down",
            Self::Failed(_) => "failed",
            Self::Removed => "removed",
        }
    }

    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Ready(p) | Self::Parked(p) => Some(p.as_str()),
            Self::Provisioning | Self::TearingDown | Self::Failed(_) | Self::Removed => None,
        }
    }

    pub fn validate(&self) -> Result<(), StateError> {
        match self {
            Self::Ready(p) | Self::Parked(p) => validate_non_empty("path", p),
            Self::Failed(reason) => validate_non_empty("reason", reason),
            Self::Provisioning | Self::TearingDown | Self::Removed => Ok(()),
        }
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        next.validate()?;
        if matches!(self, Self::Removed) && !matches!(next, Self::Removed) {
            return Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            });
        }
        Ok(next)
    }

    pub fn parse_parts(
        raw_status: &str,
        path: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Self, StateError> {
        let state = match raw_status.trim().to_ascii_lowercase().as_str() {
            "provisioning" | "pending" => Self::Provisioning,
            "ready" | "active" => Self::Ready(path.unwrap_or_default().trim().to_owned()),
            "parked" | "sleeping" => Self::Parked(path.unwrap_or_default().trim().to_owned()),
            "tearing_down" | "teardown" | "removing" => Self::TearingDown,
            "failed" | "error" => Self::Failed(
                reason
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("environment_failed")
                    .to_owned(),
            ),
            "removed" | "deleted" => Self::Removed,
            other => {
                return Err(StateError::InvalidValue {
                    field: "environment_status",
                    reason: format!("unknown environment lifecycle {other:?}"),
                });
            }
        };
        state.validate()?;
        Ok(state)
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Provisioning => json!({ "provisioning": [] }),
            Self::Ready(path) => json!({ "ready": path }),
            Self::Parked(path) => json!({ "parked": path }),
            Self::TearingDown => json!({ "tearingDown": [] }),
            Self::Failed(reason) => json!({ "failed": reason }),
            Self::Removed => json!({ "removed": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("provisioning") || obj.contains_key("Provisioning") {
                return Ok(Self::Provisioning);
            }
            if obj.contains_key("tearingDown") || obj.contains_key("TearingDown") {
                return Ok(Self::TearingDown);
            }
            if obj.contains_key("removed") || obj.contains_key("Removed") {
                return Ok(Self::Removed);
            }
            if let Some(inner) = obj.get("ready").or_else(|| obj.get("Ready")) {
                let s = Self::Ready(extract_sats_field_str(inner, "path").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
            if let Some(inner) = obj.get("parked").or_else(|| obj.get("Parked")) {
                let s = Self::Parked(extract_sats_field_str(inner, "path").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
            if let Some(inner) = obj.get("failed").or_else(|| obj.get("Failed")) {
                let s = Self::Failed(extract_sats_field_str(inner, "reason").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
        }
        Err(StateError::Decode {
            ty: "EnvironmentLifecycle",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedMessage {
    pub claim_token: String,
    pub claimed_at_ms: i64,
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueuedMessageState {
    Waiting(Option<String>),
    Claimed(ClaimedMessage),
    Dispatched,
    Cancelled(String),
    Failed(String),
}

impl QueuedMessageState {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Waiting(_) => "waiting",
            Self::Claimed(_) => "claimed",
            Self::Dispatched => "dispatched",
            Self::Cancelled(_) => "cancelled",
            Self::Failed(_) => "failed",
        }
    }

    pub fn validate(&self) -> Result<(), StateError> {
        match self {
            Self::Claimed(c) => validate_non_empty("claim_token", &c.claim_token),
            Self::Cancelled(r) => validate_non_empty("reason", r),
            Self::Failed(r) => validate_non_empty("reason", r),
            Self::Waiting(_) | Self::Dispatched => Ok(()),
        }
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        next.validate()?;
        match (&self, &next) {
            (Self::Waiting(_), Self::Waiting(_))
            | (Self::Waiting(_), Self::Claimed(_))
            | (Self::Waiting(_), Self::Cancelled(_))
            | (Self::Waiting(_), Self::Failed(_))
            | (Self::Claimed(_), Self::Dispatched)
            | (Self::Claimed(_), Self::Waiting(_))
            | (Self::Claimed(_), Self::Failed(_))
            | (Self::Claimed(_), Self::Cancelled(_))
            | (Self::Failed(_), Self::Waiting(_))
            | (Self::Failed(_), Self::Cancelled(_)) => Ok(next),
            _ => Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            }),
        }
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Waiting(reason) => json!({ "waiting": sats_opt(reason.as_deref()) }),
            Self::Claimed(c) => json!({
                "claimed": {
                    "claim_token": c.claim_token,
                    "claimed_at_ms": c.claimed_at_ms
                }
            }),
            Self::Dispatched => json!({ "dispatched": [] }),
            Self::Cancelled(reason) => json!({ "cancelled": reason }),
            Self::Failed(reason) => json!({ "failed": reason }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("dispatched") || obj.contains_key("Dispatched") {
                return Ok(Self::Dispatched);
            }
            if let Some(inner) = obj.get("waiting").or_else(|| obj.get("Waiting")) {
                return Ok(Self::Waiting(
                    parse_sats_opt(inner)
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                ));
            }
            if let Some(inner) = obj.get("claimed").or_else(|| obj.get("Claimed")) {
                let claim_token = extract_sats_field_str(inner, "claim_token").unwrap_or_default();
                let claimed_at_ms = extract_sats_field_i64(inner, "claimed_at_ms").unwrap_or(0);
                let s = Self::Claimed(ClaimedMessage {
                    claim_token,
                    claimed_at_ms,
                });
                s.validate()?;
                return Ok(s);
            }
            if let Some(inner) = obj.get("cancelled").or_else(|| obj.get("Cancelled")) {
                let s =
                    Self::Cancelled(extract_sats_field_str(inner, "reason").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
            if let Some(inner) = obj.get("failed").or_else(|| obj.get("Failed")) {
                let s = Self::Failed(extract_sats_field_str(inner, "reason").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
        }
        Err(StateError::Decode {
            ty: "QueuedMessageState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InteractionState {
    Pending,
    Resolved(String),
    Expired,
    Cancelled(String),
}

impl InteractionState {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Resolved(_) => "resolved",
            Self::Expired => "expired",
            Self::Cancelled(_) => "cancelled",
        }
    }

    pub fn validate(&self) -> Result<(), StateError> {
        match self {
            Self::Resolved(json) => validate_non_empty("resolution", json),
            Self::Cancelled(reason) => validate_non_empty("reason", reason),
            Self::Pending | Self::Expired => Ok(()),
        }
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        next.validate()?;
        match (&self, &next) {
            (Self::Pending, Self::Pending)
            | (Self::Pending, Self::Resolved(_))
            | (Self::Pending, Self::Expired)
            | (Self::Pending, Self::Cancelled(_)) => Ok(next),
            _ => Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            }),
        }
    }

    pub fn parse_parts(
        raw_status: &str,
        resolution: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Self, StateError> {
        let state = match raw_status.trim().to_ascii_lowercase().as_str() {
            "pending" | "open" => Self::Pending,
            "resolved" | "answered" | "approved" => Self::Resolved(
                resolution
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("{}")
                    .to_owned(),
            ),
            "expired" | "timed_out" => Self::Expired,
            "cancelled" | "canceled" | "dismissed" | "denied" => Self::Cancelled(
                reason
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("cancelled")
                    .to_owned(),
            ),
            other => {
                return Err(StateError::InvalidValue {
                    field: "interaction_status",
                    reason: format!("unknown interaction status {other:?}"),
                });
            }
        };
        state.validate()?;
        Ok(state)
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Pending => json!({ "pending": [] }),
            Self::Resolved(res) => json!({ "resolved": res }),
            Self::Expired => json!({ "expired": [] }),
            Self::Cancelled(reason) => json!({ "cancelled": reason }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("pending") || obj.contains_key("Pending") {
                return Ok(Self::Pending);
            }
            if obj.contains_key("expired") || obj.contains_key("Expired") {
                return Ok(Self::Expired);
            }
            if let Some(inner) = obj.get("resolved").or_else(|| obj.get("Resolved")) {
                let s =
                    Self::Resolved(extract_sats_field_str(inner, "resolution").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
            if let Some(inner) = obj.get("cancelled").or_else(|| obj.get("Cancelled")) {
                let s =
                    Self::Cancelled(extract_sats_field_str(inner, "reason").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
        }
        Err(StateError::Decode {
            ty: "InteractionState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}
