use crate::primitives::{StateError, extract_sats_field_str, validate_non_empty};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
                return Ok(Self::Failed(
                    extract_sats_field_str(inner, "reason").unwrap_or_default(),
                ));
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
