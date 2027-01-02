mod auto;
mod spec;
mod template;

use crate::StateError;
use serde::{Deserialize, Serialize};

pub use auto::{AUTO_UPDATE_STATE_SCHEMA_VERSION, AutoUpdateState, PendingAutoUpdate};
pub use spec::{
    UpdateOperation, UpdateOperationKind, UpdateResult, UpdateResultStatus, UpdateSpec,
};
pub use template::{
    CandidateFailureRecord, CandidateFailureStage, CandidateOutcome, TemplateGeneration,
    TemplatePointer, TemplatePromotionPhase, TemplateRegistryState,
};

pub const TEMPLATE_STATE_SCHEMA_VERSION: u32 = 1;

macro_rules! validated_string_newtype {
    ($(#[$meta:meta])* $name:ident, $field:literal, $validate:expr) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(raw: impl Into<String>) -> Result<Self, StateError> {
                let value = raw.into();
                let validator: fn(&str) -> Result<String, String> = $validate;
                match validator(&value) {
                    Ok(normalized) => Ok(Self(normalized)),
                    Err(reason) => Err(StateError::InvalidValue {
                        field: $field,
                        reason,
                    }),
                }
            }

            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = StateError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

validated_string_newtype!(RequestId, "id", |s| {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("must be 1..=64 characters".to_owned());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!("invalid characters in request id {trimmed:?}"));
    }
    Ok(trimmed.to_owned())
});

validated_string_newtype!(GitRepo, "repo", |s| {
    let trimmed = s.trim();
    let Some((owner, name)) = trimmed.split_once('/') else {
        return Err(format!("expected OWNER/REPO, got {trimmed:?}"));
    };
    if name.contains('/') {
        return Err(format!("expected single '/', got {trimmed:?}"));
    }
    for part in [owner, name] {
        if part.is_empty() || part == "." || part == ".." {
            return Err(format!("invalid repo segment in {trimmed:?}"));
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        {
            return Err(format!("invalid characters in repo {trimmed:?}"));
        }
    }
    Ok(trimmed.to_owned())
});

validated_string_newtype!(GitRef, "ref", |s| {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return Err("must be 1..=80 characters".to_owned());
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.contains("..")
        || trimmed.ends_with(".lock")
    {
        return Err(format!("unsafe git ref {trimmed:?}"));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        return Err(format!("invalid characters in git ref {trimmed:?}"));
    }
    Ok(trimmed.to_owned())
});

validated_string_newtype!(GitSha, "builder_sha", |s| {
    let lower = s.trim().to_ascii_lowercase();
    if lower.len() != 40
        || !lower
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(format!("expected 40 hex chars, got {s:?}"));
    }
    Ok(lower)
});

validated_string_newtype!(SemVer, "core_version", |s| {
    let trimmed = s.trim();
    let mut parts = trimmed.split('.');
    let (Some(maj), Some(min), Some(pat), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!("expected MAJOR.MINOR.PATCH, got {trimmed:?}"));
    };
    for p in [maj, min, pat] {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid semver component {p:?} in {trimmed:?}"));
        }
        p.parse::<u32>()
            .map_err(|_| format!("semver component out of range in {trimmed:?}"))?;
    }
    Ok(trimmed.to_owned())
});

validated_string_newtype!(Sha256Hex, "core_sha256", |s| {
    let lower = s.trim().to_ascii_lowercase();
    if lower.len() != 64
        || !lower
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(format!("expected 64 hex chars, got {s:?}"));
    }
    Ok(lower)
});

validated_string_newtype!(TemplateName, "template_name", |s| {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 63 {
        return Err("must be 1..=63 characters".to_owned());
    }
    let bytes = trimmed.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return Err(format!(
            "LXD template name {trimmed:?} must start with [a-z]"
        ));
    }
    if bytes.ends_with(b"-") {
        return Err(format!(
            "LXD template name {trimmed:?} must not end with '-'"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return Err(format!(
            "LXD template name {trimmed:?} allows only [a-z0-9-]"
        ));
    }
    Ok(trimmed.to_owned())
});

validated_string_newtype!(NonEmptyText, "text", |s| {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("must not be empty".to_owned());
    }
    if trimmed.len() > 4096 {
        return Err("exceeds 4096 bytes".to_owned());
    }
    if trimmed.contains('\0') {
        return Err("must not contain NUL bytes".to_owned());
    }
    Ok(trimmed.to_owned())
});
