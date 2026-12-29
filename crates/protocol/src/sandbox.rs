use crate::primitives::{StateError, parse_sats_opt, sats_opt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesiredSandboxState {
    Running,
    Stopped,
    Archived,
}

impl DesiredSandboxState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Stopped => "stopped",
            Self::Archived => "archived",
        }
    }

    #[must_use]
    pub const fn after_idle_sleep(self) -> Self {
        match self {
            Self::Archived => Self::Archived,
            Self::Running | Self::Stopped => Self::Stopped,
        }
    }

    pub fn to_sats_json(self) -> Value {
        match self {
            Self::Running => json!({ "running": [] }),
            Self::Stopped => json!({ "stopped": [] }),
            Self::Archived => json!({ "archived": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(s) = v.as_str() {
            return match s {
                "running" | "Running" => Ok(Self::Running),
                "stopped" | "Stopped" => Ok(Self::Stopped),
                "archived" | "Archived" => Ok(Self::Archived),
                other => Err(StateError::Decode {
                    ty: "DesiredSandboxState",
                    reason: format!("unknown variant {other:?}"),
                }),
            };
        }
        if let Some(obj) = v.as_object() {
            if obj.contains_key("running") || obj.contains_key("Running") {
                return Ok(Self::Running);
            }
            if obj.contains_key("stopped") || obj.contains_key("Stopped") {
                return Ok(Self::Stopped);
            }
            if obj.contains_key("archived") || obj.contains_key("Archived") {
                return Ok(Self::Archived);
            }
        }
        Err(StateError::Decode {
            ty: "DesiredSandboxState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxLifecycle {
    Provisioning,
    Running(Option<String>),
    Stopped(Option<String>),
    Missing,
}

impl SandboxLifecycle {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Provisioning => "provisioning",
            Self::Running(_) => "running",
            Self::Stopped(_) => "stopped",
            Self::Missing => "missing",
        }
    }

    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Running(session_id) | Self::Stopped(session_id) => session_id.as_deref(),
            Self::Provisioning | Self::Missing => None,
        }
    }

    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running(_))
    }

    #[must_use]
    pub fn with_session(self, session_id: Option<String>) -> Self {
        match self {
            Self::Running(_) => Self::Running(session_id),
            Self::Stopped(_) => Self::Stopped(session_id),
            Self::Provisioning => Self::Provisioning,
            Self::Missing => Self::Missing,
        }
    }

    #[must_use]
    pub fn after_stop(self, observed: LxcObservedState) -> Self {
        match observed {
            LxcObservedState::Missing => Self::Missing,
            LxcObservedState::Running | LxcObservedState::Stopped => {
                Self::Stopped(self.session_id().map(ToOwned::to_owned))
            }
        }
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        match (&self, &next) {
            (Self::Missing, Self::Stopped(_)) => Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            }),
            _ => Ok(next),
        }
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Provisioning => json!({ "provisioning": [] }),
            Self::Running(session_id) => json!({ "running": sats_opt(session_id.as_deref()) }),
            Self::Stopped(session_id) => json!({ "stopped": sats_opt(session_id.as_deref()) }),
            Self::Missing => json!({ "missing": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("provisioning") || obj.contains_key("Provisioning") {
                return Ok(Self::Provisioning);
            }
            if obj.contains_key("missing") || obj.contains_key("Missing") {
                return Ok(Self::Missing);
            }
            if let Some(inner) = obj.get("running").or_else(|| obj.get("Running")) {
                return Ok(Self::Running(
                    parse_sats_opt(inner)
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                ));
            }
            if let Some(inner) = obj.get("stopped").or_else(|| obj.get("Stopped")) {
                return Ok(Self::Stopped(
                    parse_sats_opt(inner)
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                ));
            }
        }
        Err(StateError::Decode {
            ty: "SandboxLifecycle",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxcObservedState {
    Missing,
    Stopped,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxWakePlan {
    Reuse,
    Resume,
    CreateFromTemplate,
    OrphanedExisting(LxcObservedState),
}

#[must_use]
pub const fn resolve_wake_plan(has_record: bool, observed: LxcObservedState) -> SandboxWakePlan {
    match (has_record, observed) {
        (true, LxcObservedState::Running) => SandboxWakePlan::Reuse,
        (true, LxcObservedState::Stopped) => SandboxWakePlan::Resume,
        (_, LxcObservedState::Missing) => SandboxWakePlan::CreateFromTemplate,
        (false, observed) => SandboxWakePlan::OrphanedExisting(observed),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainOutcome {
    Drained,
    Busy,
    Unreachable { reason: String },
}

impl DrainOutcome {
    #[must_use]
    pub const fn is_stoppable(&self) -> bool {
        !matches!(self, Self::Busy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaperAction {
    Keep,
    Sleep,
    Delete,
}

const MS_PER_DAY: i64 = 86_400_000;

#[must_use]
pub fn decide_reaper_action(
    desired: DesiredSandboxState,
    is_running: bool,
    idle_ms: i64,
    idle_sleep_ms: Option<i64>,
    auto_delete: AutoDeletePolicy,
) -> ReaperAction {
    if let Some(days) = auto_delete.days()
        && idle_ms >= days.saturating_mul(MS_PER_DAY)
    {
        return ReaperAction::Delete;
    }
    if is_running
        && (matches!(
            desired,
            DesiredSandboxState::Stopped | DesiredSandboxState::Archived
        ) || idle_sleep_ms.is_some_and(|limit| limit > 0 && idle_ms >= limit))
    {
        return ReaperAction::Sleep;
    }
    ReaperAction::Keep
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadAccessLevel {
    Off,
    Read,
    Full,
}

impl ThreadAccessLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Read => "read",
            Self::Full => "full",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw {
            "off" => Ok(Self::Off),
            "read" => Ok(Self::Read),
            "full" => Ok(Self::Full),
            other => Err(StateError::InvalidValue {
                field: "thread_access_level",
                reason: format!("invalid thread access level {other:?}"),
            }),
        }
    }

    #[must_use]
    pub fn lower_to(self, requested: Self) -> Self {
        self.min(requested)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoDeletePolicy {
    Never,
    Days30,
    Days90,
    Days180,
    Days365,
}

impl AutoDeletePolicy {
    pub fn from_json(v: &Value) -> Result<Self, StateError> {
        if v.is_null() {
            return Ok(Self::Never);
        }
        if v.as_f64().is_some_and(|f| f.fract() != 0.0) {
            return Err(StateError::InvalidValue {
                field: "auto_delete_days",
                reason: format!("non-integer retention days {v}"),
            });
        }
        match v.as_i64() {
            Some(30) => Ok(Self::Days30),
            Some(90) => Ok(Self::Days90),
            Some(180) => Ok(Self::Days180),
            Some(365) => Ok(Self::Days365),
            _ => Err(StateError::InvalidValue {
                field: "auto_delete_days",
                reason: format!("expected null, 30, 90, 180, or 365; got {v}"),
            }),
        }
    }

    #[must_use]
    pub const fn days(self) -> Option<i64> {
        match self {
            Self::Never => None,
            Self::Days30 => Some(30),
            Self::Days90 => Some(90),
            Self::Days180 => Some(180),
            Self::Days365 => Some(365),
        }
    }

    #[must_use]
    pub fn to_json(self) -> Value {
        match self.days() {
            Some(d) => json!(d),
            None => Value::Null,
        }
    }
}
