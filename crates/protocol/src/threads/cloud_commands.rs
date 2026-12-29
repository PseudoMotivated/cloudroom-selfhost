use crate::primitives::{StateError, extract_sats_field_str, validate_non_empty};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
                (
                    "unarchiveSession",
                    "UnarchiveSession",
                    Self::UnarchiveSession,
                ),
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
