//! Domain types and state machines shared between `cloudroom-stdb-module` (WASM)
//! and `cloudroom-stdb-bridge` (native server).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

pub const SANDBOX_PORT_MIN: u16 = 20_000;
pub const SANDBOX_PORT_MAX: u16 = 29_999;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StateError {
    #[error("illegal transition from {from} to {to}")]
    IllegalTransition { from: &'static str, to: &'static str },
    #[error("invalid value for {field}: {reason}")]
    InvalidValue { field: &'static str, reason: String },
    #[error("failed to decode SATS-JSON for {ty}: {reason}")]
    Decode { ty: &'static str, reason: String },
}

// ---------------------------------------------------------------------------
// Validated domain primitives
// ---------------------------------------------------------------------------

/// Loopback host port allocated to a sandbox Core proxy (`20_000..=29_999`).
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

/// Validated non-empty trimmed string helper.
pub fn validate_non_empty(field: &'static str, value: &str) -> Result<(), StateError> {
    if value.trim().is_empty() {
        return Err(StateError::InvalidValue {
            field,
            reason: "must not be empty".to_owned(),
        });
    }
    Ok(())
}

/// Strict environment variable name (`[A-Za-z_][A-Za-z0-9_]*`).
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

// ---------------------------------------------------------------------------
// 1. Sandbox Lifecycle State Machine
// ---------------------------------------------------------------------------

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

    /// Idle sleep preserves `Archived`; any other desired state transitions to `Stopped`.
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

/// Runtime lifecycle of an LXD sandbox.
/// Only `Running` and `Stopped` carry an optional `session_id`.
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

    /// Updates `session_id` only for variants that can hold one (`Running`, `Stopped`).
    #[must_use]
    pub fn with_session(self, session_id: Option<String>) -> Self {
        match self {
            Self::Running(_) => Self::Running(session_id),
            Self::Stopped(_) => Self::Stopped(session_id),
            Self::Provisioning => Self::Provisioning,
            Self::Missing => Self::Missing,
        }
    }

    /// Computes lifecycle after a stop attempt given the observed LXD state.
    #[must_use]
    pub fn after_stop(self, observed: LxcObservedState) -> Self {
        match observed {
            LxcObservedState::Missing => Self::Missing,
            LxcObservedState::Running | LxcObservedState::Stopped => {
                Self::Stopped(self.session_id().map(ToOwned::to_owned))
            }
        }
    }

    /// Enforce legal sandbox lifecycle transitions:
    /// - `Missing` cannot jump directly to `Stopped` without provisioning or running.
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

// ---------------------------------------------------------------------------
// 2. Cross-Sandbox Relay State Machine
// ---------------------------------------------------------------------------

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayAction {
    Tell,
    Report,
    Stop,
    Compact,
    QueueList,
    QueueDelete,
    QueueClear,
    Archive,
    Pin,
}

impl RelayAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tell => "tell",
            Self::Report => "report",
            Self::Stop => "stop",
            Self::Compact => "compact",
            Self::QueueList => "queue_list",
            Self::QueueDelete => "queue_delete",
            Self::QueueClear => "queue_clear",
            Self::Archive => "archive",
            Self::Pin => "pin",
        }
    }

    /// `Pin` is recorded in diagnostics without waking or forwarding to Core.
    #[must_use]
    pub const fn is_forwarded(self) -> bool {
        !matches!(self, Self::Pin)
    }

    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw {
            "tell" => Ok(Self::Tell),
            "report" => Ok(Self::Report),
            "stop" => Ok(Self::Stop),
            "compact" => Ok(Self::Compact),
            "queue_list" => Ok(Self::QueueList),
            "queue_delete" => Ok(Self::QueueDelete),
            "queue_clear" => Ok(Self::QueueClear),
            "archive" => Ok(Self::Archive),
            "pin" => Ok(Self::Pin),
            other => Err(StateError::InvalidValue {
                field: "action",
                reason: format!("unsupported relay action {other:?}"),
            }),
        }
    }

    pub fn to_sats_json(self) -> Value {
        match self {
            Self::Tell => json!({ "tell": [] }),
            Self::Report => json!({ "report": [] }),
            Self::Stop => json!({ "stop": [] }),
            Self::Compact => json!({ "compact": [] }),
            Self::QueueList => json!({ "queueList": [] }),
            Self::QueueDelete => json!({ "queueDelete": [] }),
            Self::QueueClear => json!({ "queueClear": [] }),
            Self::Archive => json!({ "archive": [] }),
            Self::Pin => json!({ "pin": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(s) = v.as_str() {
            return Self::parse(&s.to_ascii_lowercase());
        }
        if let Some(obj) = v.as_object() {
            for (k, alt, variant) in [
                ("tell", "Tell", Self::Tell),
                ("report", "Report", Self::Report),
                ("stop", "Stop", Self::Stop),
                ("compact", "Compact", Self::Compact),
                ("queueList", "QueueList", Self::QueueList),
                ("queueDelete", "QueueDelete", Self::QueueDelete),
                ("queueClear", "QueueClear", Self::QueueClear),
                ("archive", "Archive", Self::Archive),
                ("pin", "Pin", Self::Pin),
            ] {
                if obj.contains_key(k) || obj.contains_key(alt) {
                    return Ok(variant);
                }
            }
        }
        Err(StateError::Decode {
            ty: "RelayAction",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

/// Relay message delivery state.
/// Delivery state of a cross-sandbox relay message.
/// `Failed` and `TargetGone` require a non-empty reason; terminal states cannot transition again.
#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayDeliveryState {
    Pending,
    Delivered,
    Failed(String),
    TargetGone(String),
}

impl RelayDeliveryState {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::Failed(_) => "failed",
            Self::TargetGone(_) => "gone",
        }
    }

    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Failed(r) | Self::TargetGone(r) => Some(r.as_str()),
            Self::Pending | Self::Delivered => None,
        }
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        match (&self, &next) {
            (Self::Pending, Self::Delivered) => Ok(next),
            (Self::Pending, Self::Failed(reason)) | (Self::Pending, Self::TargetGone(reason)) => {
                validate_non_empty("reason", reason)?;
                Ok(next)
            }
            _ => Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            }),
        }
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Pending => json!({ "pending": [] }),
            Self::Delivered => json!({ "delivered": [] }),
            Self::Failed(reason) => json!({ "failed": reason }),
            Self::TargetGone(reason) => json!({ "targetGone": reason }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("pending") || obj.contains_key("Pending") {
                return Ok(Self::Pending);
            }
            if obj.contains_key("delivered") || obj.contains_key("Delivered") {
                return Ok(Self::Delivered);
            }
            if let Some(inner) = obj.get("failed").or_else(|| obj.get("Failed")) {
                return Ok(Self::Failed(extract_sats_field_str(inner, "reason").unwrap_or_default()));
            }
            if let Some(inner) = obj.get("targetGone").or_else(|| obj.get("TargetGone")) {
                return Ok(Self::TargetGone(
                    extract_sats_field_str(inner, "reason").unwrap_or_default(),
                ));
            }
        }
        Err(StateError::Decode {
            ty: "RelayDeliveryState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

// ---------------------------------------------------------------------------
// 3. Automation Loop Mode State Machine
// ---------------------------------------------------------------------------

/// Loop scheduling mode.
/// Scheduling mode for an automation loop (`Active` requires `interval_secs >= 1`).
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

// ---------------------------------------------------------------------------
// 4. Loop Run Outbox State Machine
// ---------------------------------------------------------------------------

#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchedLoopRun {
    pub request_id: String,
    pub woke_sandbox: bool,
}

/// Outbox execution state for a single scheduled loop firing.
///
/// Legal transitions:
/// - `Pending -> Dispatched | Skipped | Failed`
/// - `Dispatched -> Done | Failed`
/// - `Done`, `Skipped`, `Failed` are strictly terminal.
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
            (Self::Pending, Self::Failed(error))
            | (Self::Dispatched(_), Self::Failed(error)) => {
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

// ---------------------------------------------------------------------------
// 5. Thread Lifecycle State Machine (Phase-2 ready)
// ---------------------------------------------------------------------------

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

    /// `Deleted` is terminal: a deleted thread cannot transition back to any live state.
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

// ---------------------------------------------------------------------------
// 6. Ordered Thread Access Policy & Auto-Delete Retention Policy
// ---------------------------------------------------------------------------

/// Monotonically ordered thread access level (`Off < Read < Full`).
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

    /// Monotone lowering: never raises access above `self`.
    #[must_use]
    pub fn lower_to(self, requested: Self) -> Self {
        self.min(requested)
    }
}

/// Allowed auto-delete retention windows. Invalid day counts cannot be represented.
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

/// Pure reaper decision for a tracked sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaperAction {
    Keep,
    Sleep,
    Delete,
}

/// Observed LXD container state used for explicit wake/stop planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LxcObservedState {
    Missing,
    Stopped,
    Running,
}

/// Explicit wake plan derived from `(has_record, LxcObservedState)`.
/// Unregistered containers that already exist in LXD cannot fall through to `CreateFromTemplate`.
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

/// Outcome of calling Core `POST /v1/drain {"hold": true}` before stopping a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainOutcome {
    Drained,
    Busy,
    Unreachable { reason: String },
}

impl DrainOutcome {
    /// Only an explicitly `Busy` Core blocks stopping; drained or dead containers are stoppable.
    #[must_use]
    pub const fn is_stoppable(&self) -> bool {
        !matches!(self, Self::Busy)
    }
}

/// Explicit kind for automation records (`loop` vs one-shot `wake`).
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

/// Explicit origin for automation records (`app` vs `agent`).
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

const MS_PER_DAY: i64 = 86_400_000;

/// Pure lifecycle policy: evaluates retention TTL (`AutoDeletePolicy`) before idle sleep.
/// Callers must still drain a running sandbox via Core `/v1/drain` before executing `Sleep` or `Delete`.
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

// ---------------------------------------------------------------------------
// 7. Phase-2A Consolidation State Machines (SQLite -> SpacetimeDB)
// ---------------------------------------------------------------------------

/// Lifecycle of a project workspace environment (consolidating SQLite `environments`).
/// Lifecycle of a workspace environment (`Ready` and `Parked` require a workspace path; `Removed` is terminal).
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

    pub fn parse_parts(raw_status: &str, path: Option<&str>, reason: Option<&str>) -> Result<Self, StateError> {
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

/// Queue state for a deferred/queued thread message (consolidating SQLite `queued_thread_messages`).
/// Lifecycle of a queued thread message (`Waiting -> Claimed -> Dispatched | Failed | Cancelled`).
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
                let s = Self::Cancelled(extract_sats_field_str(inner, "reason").unwrap_or_default());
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

/// Resolution state for a pending user interaction (consolidating SQLite `pending_interactions`).
/// Lifecycle of a pending user interaction (`Pending -> Resolved | Expired | Cancelled`).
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
                let s = Self::Resolved(extract_sats_field_str(inner, "resolution").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
            if let Some(inner) = obj.get("cancelled").or_else(|| obj.get("Cancelled")) {
                let s = Self::Cancelled(extract_sats_field_str(inner, "reason").unwrap_or_default());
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

/// Exhaustive Cloudroom command kind (matches `cloudroom_commands.command` in `gui/packages/db/src/schema.ts`).
#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CloudCommandKind {
    Prompt,
    Stop,
    Resume,
    Sleep,
    Edit,
    Cancel,
    Reorder,
    Steer,
    Compact,
    Clear,
    Goal,
    Rewind,
    Attach,
    Title,
    Teleport,
    SideChat,
    Model,
    UnarchiveSession,
}

impl CloudCommandKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Stop => "stop",
            Self::Resume => "resume",
            Self::Sleep => "sleep",
            Self::Edit => "edit",
            Self::Cancel => "cancel",
            Self::Reorder => "reorder",
            Self::Steer => "steer",
            Self::Compact => "compact",
            Self::Clear => "clear",
            Self::Goal => "goal",
            Self::Rewind => "rewind",
            Self::Attach => "attach",
            Self::Title => "title",
            Self::Teleport => "teleport",
            Self::SideChat => "side_chat",
            Self::Model => "model",
            Self::UnarchiveSession => "unarchive_session",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "prompt" => Ok(Self::Prompt),
            "stop" => Ok(Self::Stop),
            "resume" => Ok(Self::Resume),
            "sleep" => Ok(Self::Sleep),
            "edit" => Ok(Self::Edit),
            "cancel" => Ok(Self::Cancel),
            "reorder" => Ok(Self::Reorder),
            "steer" => Ok(Self::Steer),
            "compact" => Ok(Self::Compact),
            "clear" => Ok(Self::Clear),
            "goal" => Ok(Self::Goal),
            "rewind" => Ok(Self::Rewind),
            "attach" => Ok(Self::Attach),
            "title" => Ok(Self::Title),
            "teleport" => Ok(Self::Teleport),
            "side_chat" => Ok(Self::SideChat),
            "model" => Ok(Self::Model),
            "unarchive_session" => Ok(Self::UnarchiveSession),
            other => Err(StateError::InvalidValue {
                field: "command_kind",
                reason: format!("unknown cloud command kind {other:?}"),
            }),
        }
    }

    pub fn to_sats_json(self) -> Value {
        let name = match self {
            Self::Prompt => "prompt",
            Self::Stop => "stop",
            Self::Resume => "resume",
            Self::Sleep => "sleep",
            Self::Edit => "edit",
            Self::Cancel => "cancel",
            Self::Reorder => "reorder",
            Self::Steer => "steer",
            Self::Compact => "compact",
            Self::Clear => "clear",
            Self::Goal => "goal",
            Self::Rewind => "rewind",
            Self::Attach => "attach",
            Self::Title => "title",
            Self::Teleport => "teleport",
            Self::SideChat => "sideChat",
            Self::Model => "model",
            Self::UnarchiveSession => "unarchiveSession",
        };
        json!({ name: [] })
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(s) = v.as_str() {
            return Self::parse(s);
        }
        if let Some(obj) = v.as_object() {
            for (k, alt, variant) in [
                ("prompt", "Prompt", Self::Prompt),
                ("stop", "Stop", Self::Stop),
                ("resume", "Resume", Self::Resume),
                ("sleep", "Sleep", Self::Sleep),
                ("edit", "Edit", Self::Edit),
                ("cancel", "Cancel", Self::Cancel),
                ("reorder", "Reorder", Self::Reorder),
                ("steer", "Steer", Self::Steer),
                ("compact", "Compact", Self::Compact),
                ("clear", "Clear", Self::Clear),
                ("goal", "Goal", Self::Goal),
                ("rewind", "Rewind", Self::Rewind),
                ("attach", "Attach", Self::Attach),
                ("title", "Title", Self::Title),
                ("teleport", "Teleport", Self::Teleport),
                ("sideChat", "SideChat", Self::SideChat),
                ("model", "Model", Self::Model),
                ("unarchiveSession", "UnarchiveSession", Self::UnarchiveSession),
            ] {
                if obj.contains_key(k) || obj.contains_key(alt) {
                    return Ok(variant);
                }
            }
        }
        Err(StateError::Decode {
            ty: "CloudCommandKind",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

/// Execution state for a cloudroom command (consolidating SQLite `cloudroom_commands`).
///
/// Legal transitions:
/// - `Sending -> Sending | Accepted | Applied | Failed(reason) | Cancelled`
/// - `Accepted -> Applied | Failed(reason) | Cancelled`
/// - `Applied`, `Failed`, `Cancelled` are strictly terminal.
#[cfg_attr(feature = "stdb", derive(spacetimedb::SpacetimeType))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloudCommandState {
    Sending,
    Accepted,
    Applied,
    Failed(String),
    Cancelled,
}

impl CloudCommandState {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Accepted => "accepted",
            Self::Applied => "applied",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn validate(&self) -> Result<(), StateError> {
        match self {
            Self::Failed(reason) => validate_non_empty("reason", reason),
            Self::Sending | Self::Accepted | Self::Applied | Self::Cancelled => Ok(()),
        }
    }

    pub fn transition(self, next: Self) -> Result<Self, StateError> {
        next.validate()?;
        match (&self, &next) {
            (Self::Sending, Self::Sending)
            | (Self::Sending, Self::Accepted)
            | (Self::Sending, Self::Applied)
            | (Self::Sending, Self::Failed(_))
            | (Self::Sending, Self::Cancelled)
            | (Self::Accepted, Self::Applied)
            | (Self::Accepted, Self::Failed(_))
            | (Self::Accepted, Self::Cancelled) => Ok(next),
            _ => Err(StateError::IllegalTransition {
                from: self.label(),
                to: next.label(),
            }),
        }
    }

    pub fn parse_parts(raw_state: &str, reason: Option<&str>) -> Result<Self, StateError> {
        let state = match raw_state.trim().to_ascii_lowercase().as_str() {
            "sending" | "pending" | "queued" => Self::Sending,
            "accepted" | "running" => Self::Accepted,
            "applied" | "done" | "sent" | "completed" => Self::Applied,
            "failed" | "error" => Self::Failed(
                reason
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("command_failed")
                    .to_owned(),
            ),
            "cancelled" | "canceled" => Self::Cancelled,
            other => {
                return Err(StateError::InvalidValue {
                    field: "command_state",
                    reason: format!("unknown cloud command state {other:?}"),
                });
            }
        };
        state.validate()?;
        Ok(state)
    }

    pub fn to_sats_json(&self) -> Value {
        match self {
            Self::Sending => json!({ "sending": [] }),
            Self::Accepted => json!({ "accepted": [] }),
            Self::Applied => json!({ "applied": [] }),
            Self::Failed(reason) => json!({ "failed": reason }),
            Self::Cancelled => json!({ "cancelled": [] }),
        }
    }

    pub fn from_sats_json(v: &Value) -> Result<Self, StateError> {
        if let Some(obj) = v.as_object() {
            if obj.contains_key("sending") || obj.contains_key("Sending") {
                return Ok(Self::Sending);
            }
            if obj.contains_key("accepted") || obj.contains_key("Accepted") {
                return Ok(Self::Accepted);
            }
            if obj.contains_key("applied") || obj.contains_key("Applied") {
                return Ok(Self::Applied);
            }
            if obj.contains_key("cancelled") || obj.contains_key("Cancelled") {
                return Ok(Self::Cancelled);
            }
            if let Some(inner) = obj.get("failed").or_else(|| obj.get("Failed")) {
                let s = Self::Failed(extract_sats_field_str(inner, "reason").unwrap_or_default());
                s.validate()?;
                return Ok(s);
            }
        }
        Err(StateError::Decode {
            ty: "CloudCommandState",
            reason: format!("unexpected encoding {v}"),
        })
    }
}

// ---------------------------------------------------------------------------
// SATS-JSON helpers
// ---------------------------------------------------------------------------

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

fn extract_sats_field_str(container: &Value, name: &str) -> Option<String> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_str).map(ToOwned::to_owned);
    }
    if let Some(arr) = container.as_array() {
        return arr.first().and_then(Value::as_str).map(ToOwned::to_owned);
    }
    container.as_str().map(ToOwned::to_owned)
}

fn extract_sats_field_u64(container: &Value, name: &str) -> Option<u64> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_u64);
    }
    if let Some(arr) = container.as_array() {
        return arr.first().and_then(Value::as_u64);
    }
    container.as_u64()
}

fn extract_sats_field_bool(container: &Value, name: &str) -> Option<bool> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_bool);
    }
    if let Some(arr) = container.as_array() {
        return arr.get(1).and_then(Value::as_bool);
    }
    container.as_bool()
}

fn extract_sats_field_i64(container: &Value, name: &str) -> Option<i64> {
    if let Some(obj) = container.as_object() {
        return obj.get(name).and_then(Value::as_i64);
    }
    if let Some(arr) = container.as_array() {
        return arr.get(1).and_then(Value::as_i64);
    }
    container.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_port_rejects_out_of_range() {
        assert!(SandboxPort::new(0).is_err());
        assert!(SandboxPort::new(19_999).is_err());
        assert!(SandboxPort::new(30_000).is_err());
        assert_eq!(SandboxPort::new(20_000).unwrap().get(), 20_000);
        assert_eq!(SandboxPort::new(29_999).unwrap().get(), 29_999);
    }

    #[test]
    fn sandbox_lifecycle_forbids_missing_to_stopped() {
        assert!(
            SandboxLifecycle::Missing
                .transition(SandboxLifecycle::Stopped(None))
                .is_err()
        );
        assert!(
            SandboxLifecycle::Missing
                .transition(SandboxLifecycle::Provisioning)
                .is_ok()
        );
        let running = SandboxLifecycle::Running(Some("cr_1".into()));
        assert_eq!(
            SandboxLifecycle::from_sats_json(&running.to_sats_json()).unwrap(),
            running
        );
        assert!(
            running
                .transition(SandboxLifecycle::Stopped(Some("cr_1".into())))
                .is_ok()
        );
    }

    #[test]
    fn relay_delivery_is_strictly_one_way_and_requires_reasons() {
        assert!(
            RelayDeliveryState::Pending
                .transition(RelayDeliveryState::Delivered)
                .is_ok()
        );
        assert!(
            RelayDeliveryState::Pending
                .transition(RelayDeliveryState::Failed("".into()))
                .is_err()
        );
        assert!(
            RelayDeliveryState::Delivered
                .transition(RelayDeliveryState::Pending)
                .is_err()
        );
        assert!(
            RelayDeliveryState::TargetGone("local".into())
                .transition(RelayDeliveryState::Delivered)
                .is_err()
        );
    }

    #[test]
    fn loop_mode_forbids_active_zero_interval() {
        assert!(LoopMode::Active(0).validate().is_err());
        assert!(LoopMode::Paused(0).validate().is_err());
        assert_eq!(LoopMode::from_parts(false, 0), LoopMode::ManualOnly);
        assert_eq!(
            LoopMode::from_parts(false, 60).active_interval_secs(),
            Some(60)
        );
        assert_eq!(LoopMode::from_parts(true, 60).active_interval_secs(), None);
        assert_eq!(
            LoopMode::from_sats_json(&LoopMode::Active(90).to_sats_json()).unwrap(),
            LoopMode::Active(90)
        );
    }

    #[test]
    fn loop_run_state_transitions_and_sats_roundtrip() {
        let s = LoopRunState::Pending
            .transition(LoopRunState::Dispatched(DispatchedLoopRun {
                request_id: "loop_1".into(),
                woke_sandbox: true,
            }))
            .unwrap();
        let encoded = s.to_sats_json();
        assert_eq!(LoopRunState::from_sats_json(&encoded).unwrap(), s);

        let done = s.transition(LoopRunState::Done("{}".into())).unwrap();
        assert!(done.clone().transition(LoopRunState::Pending).is_err());
        assert!(
            LoopRunState::Pending
                .transition(LoopRunState::Done("{}".into()))
                .is_err()
        );
    }

    #[test]
    fn thread_deleted_is_terminal() {
        assert!(
            ThreadLifecycleState::Deleted
                .transition(ThreadLifecycleState::Active)
                .is_err()
        );
        assert!(
            ThreadLifecycleState::Idle
                .transition(ThreadLifecycleState::Deleted)
                .is_ok()
        );
    }

    #[test]
    fn phase2a_consolidation_state_machines_enforce_invariants() {
        // EnvironmentLifecycle: Ready requires non-empty path; Removed is terminal
        assert!(EnvironmentLifecycle::Ready("   ".into()).validate().is_err());
        let env = EnvironmentLifecycle::Provisioning
            .transition(EnvironmentLifecycle::Ready("/work/repo".into()))
            .unwrap();
        assert_eq!(
            EnvironmentLifecycle::from_sats_json(&env.to_sats_json()).unwrap(),
            env
        );
        let removed = env.transition(EnvironmentLifecycle::Removed).unwrap();
        assert!(removed.transition(EnvironmentLifecycle::Ready("/x".into())).is_err());

        // QueuedMessageState: Waiting -> Dispatched forbidden (must claim first); Dispatched terminal
        assert!(
            QueuedMessageState::Waiting(None)
                .transition(QueuedMessageState::Dispatched)
                .is_err()
        );
        let claimed = QueuedMessageState::Waiting(None)
            .transition(QueuedMessageState::Claimed(ClaimedMessage {
                claim_token: "tok_1".into(),
                claimed_at_ms: 1000,
            }))
            .unwrap();
        assert_eq!(
            QueuedMessageState::from_sats_json(&claimed.to_sats_json()).unwrap(),
            claimed
        );
        let dispatched = claimed.transition(QueuedMessageState::Dispatched).unwrap();
        assert!(dispatched.transition(QueuedMessageState::Waiting(None)).is_err());

        // InteractionState: Resolved requires non-empty JSON and is terminal
        assert!(
            InteractionState::Pending
                .transition(InteractionState::Resolved("".into()))
                .is_err()
        );
        let resolved = InteractionState::Pending
            .transition(InteractionState::Resolved("{\"ok\":true}".into()))
            .unwrap();
        assert!(resolved.transition(InteractionState::Expired).is_err());

        // CloudCommandState: Applied is terminal; Failed requires reason
        assert!(
            CloudCommandState::Sending
                .transition(CloudCommandState::Failed("".into()))
                .is_err()
        );
        let applied = CloudCommandState::Sending
            .transition(CloudCommandState::Accepted)
            .unwrap()
            .transition(CloudCommandState::Applied)
            .unwrap();
        assert!(applied.transition(CloudCommandState::Cancelled).is_err());
    }

    #[test]
    fn wake_plan_drain_and_loop_metadata_enforce_invariants() {
        assert_eq!(
            resolve_wake_plan(true, LxcObservedState::Running),
            SandboxWakePlan::Reuse
        );
        assert_eq!(
            resolve_wake_plan(true, LxcObservedState::Stopped),
            SandboxWakePlan::Resume
        );
        assert_eq!(
            resolve_wake_plan(false, LxcObservedState::Missing),
            SandboxWakePlan::CreateFromTemplate
        );
        assert_eq!(
            resolve_wake_plan(false, LxcObservedState::Running),
            SandboxWakePlan::OrphanedExisting(LxcObservedState::Running)
        );
        assert_eq!(
            resolve_wake_plan(false, LxcObservedState::Stopped),
            SandboxWakePlan::OrphanedExisting(LxcObservedState::Stopped)
        );

        assert_eq!(
            DesiredSandboxState::Archived.after_idle_sleep(),
            DesiredSandboxState::Archived
        );
        assert_eq!(
            DesiredSandboxState::Running.after_idle_sleep(),
            DesiredSandboxState::Stopped
        );
        assert_eq!(
            SandboxLifecycle::Provisioning.with_session(Some("s1".into())),
            SandboxLifecycle::Provisioning
        );
        assert_eq!(
            SandboxLifecycle::Running(Some("s1".into())).after_stop(LxcObservedState::Running),
            SandboxLifecycle::Stopped(Some("s1".into()))
        );
        assert_eq!(
            SandboxLifecycle::Running(Some("s1".into())).after_stop(LxcObservedState::Missing),
            SandboxLifecycle::Missing
        );

        assert!(DrainOutcome::Drained.is_stoppable());
        assert!(!DrainOutcome::Busy.is_stoppable());
        assert!(DrainOutcome::Unreachable { reason: "timeout".into() }.is_stoppable());

        assert_eq!(LoopKind::from_opt_str(Some("wake")).as_str(), "wake");
        assert_eq!(LoopKind::from_opt_str(None).as_str(), "loop");
        assert_eq!(LoopOrigin::from_opt_str(Some("agent")).as_str(), "agent");
        assert_eq!(LoopOrigin::from_opt_str(None).as_str(), "app");
    }
}

pub mod update;
