//! Explicit state machines and validated domain types for self-update and
//! atomic LXD sandbox template promotion.
//!
//! Invalid states are rejected at construction and deserialization boundaries:
//! - Validated newtypes prevent malformed identifiers, paths, refs, and hashes.
//! - `UpdateSpec` forbids incompatible field combinations across operations.
//! - `TemplatePointer` guarantees `previous != active` and forbids partial
//!   provenance on managed generations.
//! - `TemplatePromotionPhase` enforces strict stage-by-stage transitions and
//!   restricts failure stages to the phase where they can actually occur.

use crate::StateError;
use serde::{Deserialize, Serialize};

pub const TEMPLATE_STATE_SCHEMA_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Validated domain primitives
// ---------------------------------------------------------------------------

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

validated_string_newtype!(
    /// Validated self-update request ID (`^[A-Za-z0-9._-]{1,64}$`).
    RequestId,
    "id",
    |s| {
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
    }
);

validated_string_newtype!(
    /// Validated GitHub `owner/repo` identifier.
    GitRepo,
    "repo",
    |s| {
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
    }
);

validated_string_newtype!(
    /// Validated Git branch, tag, or commit ref (`1..=80`, safe subset, no `..`).
    GitRef,
    "ref",
    |s| {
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
    }
);

validated_string_newtype!(
    /// Exact 40-character lowercase hexadecimal Git commit SHA.
    GitSha,
    "builder_sha",
    |s| {
        let lower = s.trim().to_ascii_lowercase();
        if lower.len() != 40
            || !lower
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(format!("expected 40 hex chars, got {s:?}"));
        }
        Ok(lower)
    }
);

validated_string_newtype!(
    /// Strict `MAJOR.MINOR.PATCH` version string.
    SemVer,
    "core_version",
    |s| {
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
    }
);

validated_string_newtype!(
    /// Exact 64-character lowercase SHA-256 hex digest.
    Sha256Hex,
    "core_sha256",
    |s| {
        let lower = s.trim().to_ascii_lowercase();
        if lower.len() != 64
            || !lower
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(format!("expected 64 hex chars, got {s:?}"));
        }
        Ok(lower)
    }
);

validated_string_newtype!(
    /// Valid LXD instance name (`^[a-z][a-z0-9-]{0,62}$`, not ending in `-`).
    TemplateName,
    "template_name",
    |s| {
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
            return Err(format!("LXD template name {trimmed:?} must not end with '-'"));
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
    }
);

validated_string_newtype!(
    /// Trimmed non-empty UTF-8 text without NUL bytes (`1..=4096` bytes).
    NonEmptyText,
    "text",
    |s| {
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
    }
);

// ---------------------------------------------------------------------------
// 1. Self-Update Request Specification (`spec.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateOperationKind {
    Ci,
    Release,
    Gui,
    Template,
    TemplateRollback,
    InfraPlan,
    InfraApply,
}

impl UpdateOperationKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ci => "ci",
            Self::Release => "release",
            Self::Gui => "gui",
            Self::Template => "template",
            Self::TemplateRollback => "template_rollback",
            Self::InfraPlan => "infra_plan",
            Self::InfraApply => "infra_apply",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw.trim() {
            "ci" => Ok(Self::Ci),
            "release" => Ok(Self::Release),
            "gui" => Ok(Self::Gui),
            "template" => Ok(Self::Template),
            "template_rollback" => Ok(Self::TemplateRollback),
            "infra_plan" => Ok(Self::InfraPlan),
            "infra_apply" => Ok(Self::InfraApply),
            other => Err(StateError::InvalidValue {
                field: "source",
                reason: format!("unsupported update source {other:?}"),
            }),
        }
    }
}

/// Closed union of allowed self-update operations.
/// Each variant carries only the fields valid for that operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateOperation {
    Ci {
        git_ref: GitRef,
    },
    Release {
        git_ref: GitRef,
    },
    Gui {
        git_ref: GitRef,
    },
    Template {
        git_ref: GitRef,
        core_version: Option<SemVer>,
        gpu: bool,
    },
    TemplateRollback,
    InfraPlan {
        git_ref: GitRef,
    },
    InfraApply {
        git_ref: GitRef,
    },
}

impl UpdateOperation {
    #[must_use]
    pub const fn kind(&self) -> UpdateOperationKind {
        match self {
            Self::Ci { .. } => UpdateOperationKind::Ci,
            Self::Release { .. } => UpdateOperationKind::Release,
            Self::Gui { .. } => UpdateOperationKind::Gui,
            Self::Template { .. } => UpdateOperationKind::Template,
            Self::TemplateRollback => UpdateOperationKind::TemplateRollback,
            Self::InfraPlan { .. } => UpdateOperationKind::InfraPlan,
            Self::InfraApply { .. } => UpdateOperationKind::InfraApply,
        }
    }

    #[must_use]
    pub fn git_ref(&self) -> Option<&GitRef> {
        match self {
            Self::Ci { git_ref }
            | Self::Release { git_ref }
            | Self::Gui { git_ref }
            | Self::Template { git_ref, .. }
            | Self::InfraPlan { git_ref }
            | Self::InfraApply { git_ref } => Some(git_ref),
            Self::TemplateRollback => None,
        }
    }
}

/// Strictly validated request written to `/var/lib/cloudroom-selfupdate/spec.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "UpdateSpecWire", into = "UpdateSpecWire")]
pub struct UpdateSpec {
    pub id: RequestId,
    pub repo: GitRepo,
    pub operation: UpdateOperation,
}

impl UpdateSpec {
    pub fn ensure_repo_allowed(&self, allowed: &[GitRepo]) -> Result<(), StateError> {
        if allowed.contains(&self.repo) {
            Ok(())
        } else {
            Err(StateError::InvalidValue {
                field: "repo",
                reason: format!("repository '{}' is not in ALLOWED_REPOS", self.repo),
            })
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateSpecWire {
    id: RequestId,
    source: UpdateOperationKind,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    git_ref: Option<GitRef>,
    repo: GitRepo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    core_version: Option<SemVer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gpu: Option<bool>,
}

impl TryFrom<UpdateSpecWire> for UpdateSpec {
    type Error = StateError;

    fn try_from(wire: UpdateSpecWire) -> Result<Self, Self::Error> {
        let reject_template_fields = |src: &'static str,
                                      core_version: &Option<SemVer>,
                                      gpu: Option<bool>|
         -> Result<(), StateError> {
            if core_version.is_some() {
                return Err(StateError::InvalidValue {
                    field: "coreVersion",
                    reason: format!("coreVersion is only valid for source='template', not '{src}'"),
                });
            }
            if gpu.is_some() {
                return Err(StateError::InvalidValue {
                    field: "gpu",
                    reason: format!("gpu is only valid for source='template', not '{src}'"),
                });
            }
            Ok(())
        };

        let require_ref =
            |src: &'static str, git_ref: Option<GitRef>| -> Result<GitRef, StateError> {
                git_ref.ok_or_else(|| StateError::InvalidValue {
                    field: "ref",
                    reason: format!("ref is required for source='{src}'"),
                })
            };

        let operation = match wire.source {
            UpdateOperationKind::Ci => {
                reject_template_fields("ci", &wire.core_version, wire.gpu)?;
                UpdateOperation::Ci {
                    git_ref: require_ref("ci", wire.git_ref)?,
                }
            }
            UpdateOperationKind::Release => {
                reject_template_fields("release", &wire.core_version, wire.gpu)?;
                UpdateOperation::Release {
                    git_ref: require_ref("release", wire.git_ref)?,
                }
            }
            UpdateOperationKind::Gui => {
                reject_template_fields("gui", &wire.core_version, wire.gpu)?;
                UpdateOperation::Gui {
                    git_ref: require_ref("gui", wire.git_ref)?,
                }
            }
            UpdateOperationKind::Template => UpdateOperation::Template {
                git_ref: require_ref("template", wire.git_ref)?,
                core_version: wire.core_version,
                gpu: wire.gpu.unwrap_or(false),
            },
            UpdateOperationKind::TemplateRollback => {
                reject_template_fields("template_rollback", &wire.core_version, wire.gpu)?;
                if wire.git_ref.is_some() {
                    return Err(StateError::InvalidValue {
                        field: "ref",
                        reason: "ref is not allowed for source='template_rollback'".to_owned(),
                    });
                }
                UpdateOperation::TemplateRollback
            }
            UpdateOperationKind::InfraPlan => {
                reject_template_fields("infra_plan", &wire.core_version, wire.gpu)?;
                UpdateOperation::InfraPlan {
                    git_ref: require_ref("infra_plan", wire.git_ref)?,
                }
            }
            UpdateOperationKind::InfraApply => {
                reject_template_fields("infra_apply", &wire.core_version, wire.gpu)?;
                UpdateOperation::InfraApply {
                    git_ref: require_ref("infra_apply", wire.git_ref)?,
                }
            }
        };

        Ok(Self {
            id: wire.id,
            repo: wire.repo,
            operation,
        })
    }
}

impl From<UpdateSpec> for UpdateSpecWire {
    fn from(spec: UpdateSpec) -> Self {
        let source = spec.operation.kind();
        match spec.operation {
            UpdateOperation::Ci { git_ref }
            | UpdateOperation::Release { git_ref }
            | UpdateOperation::Gui { git_ref }
            | UpdateOperation::InfraPlan { git_ref }
            | UpdateOperation::InfraApply { git_ref } => Self {
                id: spec.id,
                source,
                git_ref: Some(git_ref),
                repo: spec.repo,
                core_version: None,
                gpu: None,
            },
            UpdateOperation::Template {
                git_ref,
                core_version,
                gpu,
            } => Self {
                id: spec.id,
                source,
                git_ref: Some(git_ref),
                repo: spec.repo,
                core_version,
                gpu: Some(gpu),
            },
            UpdateOperation::TemplateRollback => Self {
                id: spec.id,
                source,
                git_ref: None,
                repo: spec.repo,
                core_version: None,
                gpu: None,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Durable Template Registry Pointer State Machine (`template-state.json`)
// ---------------------------------------------------------------------------

/// Immutable provenance of a built and canary-verified sandbox template generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TemplateGeneration {
    pub name: TemplateName,
    pub builder_sha: GitSha,
    pub core_version: SemVer,
    pub core_sha256: Sha256Hex,
    pub gpu: bool,
    pub promoted_at: NonEmptyText,
}

/// Either a fully-pinned `Managed` template generation or a pre-registry `Legacy` container.
/// Partial provenance on a managed generation is unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TemplateSlot {
    #[serde(rename_all = "camelCase")]
    Managed {
        #[serde(flatten)]
        generation: TemplateGeneration,
    },
    #[serde(rename_all = "camelCase")]
    Legacy {
        name: TemplateName,
        seeded_at: NonEmptyText,
    },
}

impl TemplateSlot {
    #[must_use]
    pub fn name(&self) -> &TemplateName {
        match self {
            Self::Managed { generation } => &generation.name,
            Self::Legacy { name, .. } => name,
        }
    }

    #[must_use]
    pub const fn kind_label(&self) -> &'static str {
        match self {
            Self::Managed { .. } => "managed",
            Self::Legacy { .. } => "legacy",
        }
    }

    #[must_use]
    pub fn generation(&self) -> Option<&TemplateGeneration> {
        match self {
            Self::Managed { generation } => Some(generation),
            Self::Legacy { .. } => None,
        }
    }
}

/// Atomic active/previous template pointer.
///
/// Invariant enforced by construction and deserialization:
/// `previous` is either `None` or has a strictly distinct `TemplateName` from `active`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TemplatePointerWire", into = "TemplatePointerWire")]
pub struct TemplatePointer {
    active: TemplateSlot,
    previous: Option<TemplateSlot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TemplatePointerWire {
    active: TemplateSlot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<TemplateSlot>,
}

impl TryFrom<TemplatePointerWire> for TemplatePointer {
    type Error = StateError;

    fn try_from(wire: TemplatePointerWire) -> Result<Self, Self::Error> {
        Self::new(wire.active, wire.previous)
    }
}

impl From<TemplatePointer> for TemplatePointerWire {
    fn from(ptr: TemplatePointer) -> Self {
        Self {
            active: ptr.active,
            previous: ptr.previous,
        }
    }
}

impl TemplatePointer {
    pub fn new(active: TemplateSlot, previous: Option<TemplateSlot>) -> Result<Self, StateError> {
        if let Some(ref prev) = previous
            && prev.name() == active.name()
        {
            return Err(StateError::InvalidValue {
                field: "previous",
                reason: format!(
                    "previous template '{}' must differ from active template",
                    prev.name()
                ),
            });
        }
        Ok(Self { active, previous })
    }

    #[must_use]
    pub fn active(&self) -> &TemplateSlot {
        &self.active
    }

    #[must_use]
    pub fn previous(&self) -> Option<&TemplateSlot> {
        self.previous.as_ref()
    }

    /// Promote a verified generation to `active`, shifting prior `active` to `previous`
    /// and returning any evicted `N-2` template name eligible for garbage collection.
    pub fn promote(
        self,
        candidate: TemplateGeneration,
    ) -> Result<(Self, Option<TemplateName>), StateError> {
        if candidate.name == *self.active.name() {
            return Err(StateError::IllegalTransition {
                from: "active_template",
                to: "same_active_template",
            });
        }
        let evicted = self.previous.and_then(|old| {
            let old_name = old.name().clone();
            if old_name != candidate.name && old_name != *self.active.name() {
                Some(old_name)
            } else {
                None
            }
        });
        let next = Self::new(
            TemplateSlot::Managed {
                generation: candidate,
            },
            Some(self.active),
        )?;
        Ok((next, evicted))
    }

    /// Swap `active` and `previous`. Rejected when no `previous` generation exists.
    pub fn rollback(self) -> Result<Self, StateError> {
        let Some(prev) = self.previous else {
            return Err(StateError::IllegalTransition {
                from: "no_previous_template",
                to: "rollback",
            });
        };
        Self::new(prev, Some(self.active))
    }
}

/// Closed set of stages at which a template candidate can fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateFailureStage {
    Fetch,
    Build,
    CanaryLaunch,
    CanarySystemd,
    CanaryCoreHealth,
    CanaryHarness,
    CanaryCallback,
    CanaryAgentSudo,
    Promote,
}

impl CandidateFailureStage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Build => "build",
            Self::CanaryLaunch => "canary_launch",
            Self::CanarySystemd => "canary_systemd",
            Self::CanaryCoreHealth => "canary_core_health",
            Self::CanaryHarness => "canary_harness",
            Self::CanaryCallback => "canary_callback",
            Self::CanaryAgentSudo => "canary_agent_sudo",
            Self::Promote => "promote",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw.trim() {
            "fetch" => Ok(Self::Fetch),
            "build" => Ok(Self::Build),
            "canary_launch" => Ok(Self::CanaryLaunch),
            "canary_systemd" => Ok(Self::CanarySystemd),
            "canary_core_health" => Ok(Self::CanaryCoreHealth),
            "canary_harness" => Ok(Self::CanaryHarness),
            "canary_callback" => Ok(Self::CanaryCallback),
            "canary_agent_sudo" => Ok(Self::CanaryAgentSudo),
            "promote" => Ok(Self::Promote),
            other => Err(StateError::InvalidValue {
                field: "stage",
                reason: format!("unknown candidate failure stage {other:?}"),
            }),
        }
    }

    #[must_use]
    pub const fn is_build_phase(self) -> bool {
        matches!(self, Self::Fetch | Self::Build)
    }
}

/// Validated fields describing a failed candidate build or canary verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CandidateFailureRecord {
    pub request_id: RequestId,
    pub candidate_name: TemplateName,
    pub builder_sha: GitSha,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_version: Option<SemVer>,
    pub stage: CandidateFailureStage,
    pub reason: NonEmptyText,
    pub finished_at: NonEmptyText,
}

/// Terminal record of the most recent template update candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CandidateOutcome {
    #[serde(rename_all = "camelCase")]
    Promoted {
        request_id: RequestId,
        generation: TemplateGeneration,
        finished_at: NonEmptyText,
    },
    Failed(CandidateFailureRecord),
    #[serde(rename_all = "camelCase")]
    RolledBack {
        request_id: RequestId,
        restored_name: TemplateName,
        finished_at: NonEmptyText,
    },
}

/// Persisted template registry state (`/var/lib/cloudroom-selfupdate/template-state.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    try_from = "TemplateRegistryStateWire",
    into = "TemplateRegistryStateWire"
)]
pub struct TemplateRegistryState {
    pub pointer: TemplatePointer,
    pub last_candidate: Option<CandidateOutcome>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TemplateRegistryStateWire {
    schema_version: u32,
    pointer: TemplatePointer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_candidate: Option<CandidateOutcome>,
}

impl TryFrom<TemplateRegistryStateWire> for TemplateRegistryState {
    type Error = StateError;

    fn try_from(wire: TemplateRegistryStateWire) -> Result<Self, Self::Error> {
        if wire.schema_version != TEMPLATE_STATE_SCHEMA_VERSION {
            return Err(StateError::InvalidValue {
                field: "schemaVersion",
                reason: format!(
                    "expected schemaVersion={TEMPLATE_STATE_SCHEMA_VERSION}, got {}",
                    wire.schema_version
                ),
            });
        }
        Ok(Self {
            pointer: wire.pointer,
            last_candidate: wire.last_candidate,
        })
    }
}

impl From<TemplateRegistryState> for TemplateRegistryStateWire {
    fn from(state: TemplateRegistryState) -> Self {
        Self {
            schema_version: TEMPLATE_STATE_SCHEMA_VERSION,
            pointer: state.pointer,
            last_candidate: state.last_candidate,
        }
    }
}

impl TemplateRegistryState {
    pub fn seed_legacy(name: TemplateName, seeded_at: NonEmptyText) -> Result<Self, StateError> {
        Ok(Self {
            pointer: TemplatePointer::new(TemplateSlot::Legacy { name, seeded_at }, None)?,
            last_candidate: None,
        })
    }

    pub fn bootstrap_managed(
        request_id: RequestId,
        generation: TemplateGeneration,
        finished_at: NonEmptyText,
    ) -> Result<Self, StateError> {
        Ok(Self {
            pointer: TemplatePointer::new(
                TemplateSlot::Managed {
                    generation: generation.clone(),
                },
                None,
            )?,
            last_candidate: Some(CandidateOutcome::Promoted {
                request_id,
                generation,
                finished_at,
            }),
        })
    }

    #[must_use]
    pub fn active_template_name(&self) -> &TemplateName {
        self.pointer.active().name()
    }

    pub fn promote(
        self,
        request_id: RequestId,
        generation: TemplateGeneration,
        finished_at: NonEmptyText,
    ) -> Result<(Self, Option<TemplateName>), StateError> {
        let (pointer, evicted) = self.pointer.promote(generation.clone())?;
        Ok((
            Self {
                pointer,
                last_candidate: Some(CandidateOutcome::Promoted {
                    request_id,
                    generation,
                    finished_at,
                }),
            },
            evicted,
        ))
    }

    /// Record a failed candidate without altering the active/previous pointer.
    #[must_use]
    pub fn record_failure(self, failure: CandidateFailureRecord) -> Self {
        Self {
            pointer: self.pointer,
            last_candidate: Some(CandidateOutcome::Failed(failure)),
        }
    }

    pub fn rollback(
        self,
        request_id: RequestId,
        finished_at: NonEmptyText,
    ) -> Result<Self, StateError> {
        let pointer = self.pointer.rollback()?;
        let restored_name = pointer.active().name().clone();
        Ok(Self {
            pointer,
            last_candidate: Some(CandidateOutcome::RolledBack {
                request_id,
                restored_name,
                finished_at,
            }),
        })
    }
}

// ---------------------------------------------------------------------------
// 3. Explicit Staged Promotion State Machine (`Idle -> Building -> Canary -> Terminal`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplatePromotionPhase {
    Idle,
    Building {
        request_id: RequestId,
        candidate_name: TemplateName,
        builder_sha: GitSha,
        requested_core_version: Option<SemVer>,
        gpu: bool,
    },
    VerifyingCanary {
        request_id: RequestId,
        candidate: TemplateGeneration,
        canary_name: TemplateName,
    },
    CanaryVerified {
        request_id: RequestId,
        candidate: TemplateGeneration,
    },
    Promoted {
        request_id: RequestId,
        generation: TemplateGeneration,
        evicted_template: Option<TemplateName>,
    },
    Failed {
        request_id: RequestId,
        candidate_name: TemplateName,
        builder_sha: GitSha,
        core_version: Option<SemVer>,
        stage: CandidateFailureStage,
        reason: NonEmptyText,
    },
}

impl TemplatePromotionPhase {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Building { .. } => "building",
            Self::VerifyingCanary { .. } => "verifying_canary",
            Self::CanaryVerified { .. } => "canary_verified",
            Self::Promoted { .. } => "promoted",
            Self::Failed { .. } => "failed",
        }
    }

    pub fn begin_build(
        self,
        request_id: RequestId,
        candidate_name: TemplateName,
        builder_sha: GitSha,
        requested_core_version: Option<SemVer>,
        gpu: bool,
    ) -> Result<Self, StateError> {
        match self {
            Self::Idle => Ok(Self::Building {
                request_id,
                candidate_name,
                builder_sha,
                requested_core_version,
                gpu,
            }),
            other => Err(StateError::IllegalTransition {
                from: other.label(),
                to: "building",
            }),
        }
    }

    pub fn begin_canary(
        self,
        candidate: TemplateGeneration,
        canary_name: TemplateName,
    ) -> Result<Self, StateError> {
        match self {
            Self::Building {
                request_id,
                candidate_name,
                builder_sha,
                requested_core_version,
                gpu,
            } => {
                if candidate.name != candidate_name {
                    return Err(StateError::InvalidValue {
                        field: "candidate_name",
                        reason: format!(
                            "built candidate '{}' does not match planned '{}'",
                            candidate.name, candidate_name
                        ),
                    });
                }
                if candidate.builder_sha != builder_sha {
                    return Err(StateError::InvalidValue {
                        field: "builder_sha",
                        reason: "built candidate builder_sha mismatch".to_owned(),
                    });
                }
                if candidate.gpu != gpu {
                    return Err(StateError::InvalidValue {
                        field: "gpu",
                        reason: "built candidate gpu flag mismatch".to_owned(),
                    });
                }
                if let Some(expected_ver) = requested_core_version
                    && candidate.core_version != expected_ver
                {
                    return Err(StateError::InvalidValue {
                        field: "core_version",
                        reason: format!(
                            "built Core {} does not match pinned {}",
                            candidate.core_version, expected_ver
                        ),
                    });
                }
                if canary_name == candidate.name {
                    return Err(StateError::InvalidValue {
                        field: "canary_name",
                        reason: "canary name must differ from candidate template name".to_owned(),
                    });
                }
                Ok(Self::VerifyingCanary {
                    request_id,
                    candidate,
                    canary_name,
                })
            }
            other => Err(StateError::IllegalTransition {
                from: other.label(),
                to: "verifying_canary",
            }),
        }
    }

    pub fn canary_passed(self) -> Result<Self, StateError> {
        match self {
            Self::VerifyingCanary {
                request_id,
                candidate,
                ..
            } => Ok(Self::CanaryVerified {
                request_id,
                candidate,
            }),
            other => Err(StateError::IllegalTransition {
                from: other.label(),
                to: "canary_verified",
            }),
        }
    }

    pub fn promote(
        self,
        registry: Option<TemplateRegistryState>,
        finished_at: NonEmptyText,
    ) -> Result<(Self, TemplateRegistryState, Option<TemplateName>), StateError> {
        match self {
            Self::CanaryVerified {
                request_id,
                candidate,
            } => {
                let (next_registry, evicted) = match registry {
                    Some(existing) => {
                        existing.promote(request_id.clone(), candidate.clone(), finished_at)?
                    }
                    None => (
                        TemplateRegistryState::bootstrap_managed(
                            request_id.clone(),
                            candidate.clone(),
                            finished_at,
                        )?,
                        None,
                    ),
                };
                Ok((
                    Self::Promoted {
                        request_id,
                        generation: candidate,
                        evicted_template: evicted.clone(),
                    },
                    next_registry,
                    evicted,
                ))
            }
            other => Err(StateError::IllegalTransition {
                from: other.label(),
                to: "promoted",
            }),
        }
    }

    pub fn fail(
        self,
        stage: CandidateFailureStage,
        reason: NonEmptyText,
    ) -> Result<Self, StateError> {
        match self {
            Self::Building {
                request_id,
                candidate_name,
                builder_sha,
                requested_core_version,
                ..
            } => {
                if !stage.is_build_phase() {
                    return Err(StateError::IllegalTransition {
                        from: "building",
                        to: stage.as_str(),
                    });
                }
                Ok(Self::Failed {
                    request_id,
                    candidate_name,
                    builder_sha,
                    core_version: requested_core_version,
                    stage,
                    reason,
                })
            }
            Self::VerifyingCanary {
                request_id,
                candidate,
                ..
            } => {
                if stage.is_build_phase() {
                    return Err(StateError::IllegalTransition {
                        from: "verifying_canary",
                        to: stage.as_str(),
                    });
                }
                Ok(Self::Failed {
                    request_id,
                    candidate_name: candidate.name,
                    builder_sha: candidate.builder_sha,
                    core_version: Some(candidate.core_version),
                    stage,
                    reason,
                })
            }
            other => Err(StateError::IllegalTransition {
                from: other.label(),
                to: "failed",
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// 4. Validated Self-Update Result (`result.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateResultStatus {
    Ok,
    Error,
}

impl UpdateResultStatus {
    pub fn parse(raw: &str) -> Result<Self, StateError> {
        match raw.trim() {
            "ok" => Ok(Self::Ok),
            "error" => Ok(Self::Error),
            other => Err(StateError::InvalidValue {
                field: "status",
                reason: format!("expected 'ok' or 'error', got {other:?}"),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct UpdateResult {
    pub id: RequestId,
    pub status: UpdateResultStatus,
    pub source: UpdateOperationKind,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<GitRef>,
    pub repo: GitRepo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<NonEmptyText>,
    pub message: NonEmptyText,
    pub finished_at: NonEmptyText,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(ch: char) -> GitSha {
        GitSha::new(ch.to_string().repeat(40)).unwrap()
    }

    fn digest(ch: char) -> Sha256Hex {
        Sha256Hex::new(ch.to_string().repeat(64)).unwrap()
    }

    fn make_gen(name: &str, ch: char, ver: &str) -> TemplateGeneration {
        TemplateGeneration {
            name: TemplateName::new(name).unwrap(),
            builder_sha: sha(ch),
            core_version: SemVer::new(ver).unwrap(),
            core_sha256: digest(ch),
            gpu: false,
            promoted_at: NonEmptyText::new("2026-12-28T13:00:00Z").unwrap(),
        }
    }

    #[test]
    fn update_spec_rejects_illegal_field_combinations_and_unknown_fields() {
        let valid_tpl = r#"{"id":"upd-1","source":"template","ref":"main","repo":"PseudoMotivated/cloudroom-selfhost","coreVersion":"0.1.9","gpu":true}"#;
        let parsed: UpdateSpec = serde_json::from_str(valid_tpl).unwrap();
        assert_eq!(parsed.operation.kind(), UpdateOperationKind::Template);

        // coreVersion on ci is unrepresentable
        let bad_ci = r#"{"id":"upd-2","source":"ci","ref":"main","repo":"PseudoMotivated/cloudroom-selfhost","coreVersion":"0.1.9"}"#;
        assert!(serde_json::from_str::<UpdateSpec>(bad_ci).is_err());

        // ref on template_rollback is unrepresentable
        let bad_rb = r#"{"id":"upd-3","source":"template_rollback","ref":"main","repo":"PseudoMotivated/cloudroom-selfhost"}"#;
        assert!(serde_json::from_str::<UpdateSpec>(bad_rb).is_err());

        // unknown field rejected
        let extra = r#"{"id":"upd-4","source":"ci","ref":"main","repo":"PseudoMotivated/cloudroom-selfhost","evil":1}"#;
        assert!(serde_json::from_str::<UpdateSpec>(extra).is_err());

        // path traversal in ref rejected
        let traversal = r#"{"id":"upd-5","source":"ci","ref":"../etc","repo":"PseudoMotivated/cloudroom-selfhost"}"#;
        assert!(serde_json::from_str::<UpdateSpec>(traversal).is_err());
    }

    #[test]
    fn template_pointer_enforces_distinct_previous_and_n_minus_1_eviction() {
        let req1 = RequestId::new("upd-1").unwrap();
        let req2 = RequestId::new("upd-2").unwrap();
        let req3 = RequestId::new("upd-3").unwrap();
        let ts = NonEmptyText::new("2026-12-28T13:00:00Z").unwrap();

        let seeded = TemplateRegistryState::seed_legacy(
            TemplateName::new("cloudroom-sandbox").unwrap(),
            ts.clone(),
        )
        .unwrap();
        assert_eq!(seeded.active_template_name().as_str(), "cloudroom-sandbox");
        // Cannot rollback with no previous generation
        assert!(seeded.clone().rollback(req1.clone(), ts.clone()).is_err());

        // First promotion keeps legacy as previous, evicts nothing
        let g1 = make_gen("cloudroom-sandbox-gen1", 'a', "0.1.1");
        let (st1, evicted1) = seeded
            .promote(req1.clone(), g1.clone(), ts.clone())
            .unwrap();
        assert!(evicted1.is_none());
        assert_eq!(
            st1.active_template_name().as_str(),
            "cloudroom-sandbox-gen1"
        );
        assert_eq!(
            st1.pointer.previous().unwrap().name().as_str(),
            "cloudroom-sandbox"
        );

        // Promoting the active name again is illegal
        assert!(st1.clone().promote(req2.clone(), g1, ts.clone()).is_err());

        // Second promotion shifts gen1 to previous and evicts legacy
        let g2 = make_gen("cloudroom-sandbox-gen2", 'b', "0.1.2");
        let (st2, evicted2) = st1.promote(req2, g2, ts.clone()).unwrap();
        assert_eq!(evicted2.unwrap().as_str(), "cloudroom-sandbox");
        assert_eq!(
            st2.active_template_name().as_str(),
            "cloudroom-sandbox-gen2"
        );
        assert_eq!(
            st2.pointer.previous().unwrap().name().as_str(),
            "cloudroom-sandbox-gen1"
        );

        // Rollback swaps active and previous cleanly
        let st3 = st2.rollback(req3, ts).unwrap();
        assert_eq!(
            st3.active_template_name().as_str(),
            "cloudroom-sandbox-gen1"
        );
        assert_eq!(
            st3.pointer.previous().unwrap().name().as_str(),
            "cloudroom-sandbox-gen2"
        );

        // Failure recording preserves active/previous pointer and round-trips cleanly
        let st4 = st3.record_failure(CandidateFailureRecord {
            request_id: RequestId::new("upd-4").unwrap(),
            candidate_name: TemplateName::new("cloudroom-sandbox-bad").unwrap(),
            builder_sha: sha('d'),
            core_version: Some(SemVer::new("0.1.3").unwrap()),
            stage: CandidateFailureStage::CanaryCoreHealth,
            reason: NonEmptyText::new("core /health timed out").unwrap(),
            finished_at: NonEmptyText::new("2026-12-28T13:10:00Z").unwrap(),
        });
        assert_eq!(
            st4.active_template_name().as_str(),
            "cloudroom-sandbox-gen1"
        );
        let json = serde_json::to_string_pretty(&st4).unwrap();
        let decoded: TemplateRegistryState = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, st4);
    }

    #[test]
    fn promotion_phase_machine_enforces_strict_stage_order() {
        let req = RequestId::new("upd-10").unwrap();
        let cand_name = TemplateName::new("cloudroom-sandbox-cand1").unwrap();
        let canary_name = TemplateName::new("room-canary-10").unwrap();
        let ts = NonEmptyText::new("2026-12-28T13:05:00Z").unwrap();

        let building = TemplatePromotionPhase::Idle
            .begin_build(
                req.clone(),
                cand_name.clone(),
                sha('c'),
                Some(SemVer::new("0.2.0").unwrap()),
                false,
            )
            .unwrap();

        // Cannot fail with a canary stage during Building
        assert!(
            building
                .clone()
                .fail(
                    CandidateFailureStage::CanaryCoreHealth,
                    NonEmptyText::new("boom").unwrap(),
                )
                .is_err()
        );

        // Cannot jump straight from Building to Promoted
        assert!(building.clone().promote(None, ts.clone()).is_err());

        // Mismatched pinned Core version rejected before canary
        let wrong_ver = make_gen("cloudroom-sandbox-cand1", 'c', "0.1.9");
        assert!(
            building
                .clone()
                .begin_canary(wrong_ver, canary_name.clone())
                .is_err()
        );

        let right_gen = make_gen("cloudroom-sandbox-cand1", 'c', "0.2.0");
        let canary = building
            .begin_canary(right_gen.clone(), canary_name)
            .unwrap();

        // Cannot fail with a build stage during VerifyingCanary
        assert!(
            canary
                .clone()
                .fail(
                    CandidateFailureStage::Build,
                    NonEmptyText::new("nope").unwrap(),
                )
                .is_err()
        );

        assert!(canary.clone().promote(None, ts.clone()).is_err());
        let (promoted, registry, evicted) =
            canary.canary_passed().unwrap().promote(None, ts).unwrap();
        assert!(evicted.is_none());
        assert_eq!(promoted.label(), "promoted");
        assert_eq!(registry.active_template_name(), &right_gen.name);
        // Terminal phase cannot transition again
        assert!(
            promoted
                .fail(
                    CandidateFailureStage::Promote,
                    NonEmptyText::new("late").unwrap(),
                )
                .is_err()
        );
    }
}
