mod promotion;

use super::{
    GitSha, NonEmptyText, RequestId, SemVer, Sha256Hex, TEMPLATE_STATE_SCHEMA_VERSION, TemplateName,
};
use crate::StateError;
use serde::{Deserialize, Serialize};

pub use promotion::TemplatePromotionPhase;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TemplatePointerWire", into = "TemplatePointerWire")]
pub struct TemplatePointer {
    active: TemplateGeneration,
    previous: Option<TemplateGeneration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TemplatePointerWire {
    active: TemplateGeneration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<TemplateGeneration>,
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
    pub fn new(
        active: TemplateGeneration,
        previous: Option<TemplateGeneration>,
    ) -> Result<Self, StateError> {
        if let Some(ref prev) = previous
            && prev.name == active.name
        {
            return Err(StateError::InvalidValue {
                field: "previous",
                reason: format!(
                    "previous template '{}' must differ from active template",
                    prev.name
                ),
            });
        }
        Ok(Self { active, previous })
    }

    #[must_use]
    pub fn active(&self) -> &TemplateGeneration {
        &self.active
    }

    #[must_use]
    pub fn previous(&self) -> Option<&TemplateGeneration> {
        self.previous.as_ref()
    }

    pub fn promote(
        self,
        candidate: TemplateGeneration,
    ) -> Result<(Self, Option<TemplateName>), StateError> {
        if candidate.name == self.active.name {
            return Err(StateError::IllegalTransition {
                from: "active_template",
                to: "same_active_template",
            });
        }
        let evicted = self
            .previous
            .filter(|old| old.name != candidate.name)
            .map(|old| old.name);
        let next = Self::new(candidate, Some(self.active))?;
        Ok((next, evicted))
    }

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
    pub fn bootstrap_managed(
        request_id: RequestId,
        generation: TemplateGeneration,
        finished_at: NonEmptyText,
    ) -> Result<Self, StateError> {
        Ok(Self {
            pointer: TemplatePointer::new(generation.clone(), None)?,
            last_candidate: Some(CandidateOutcome::Promoted {
                request_id,
                generation,
                finished_at,
            }),
        })
    }

    #[must_use]
    pub fn active_template_name(&self) -> &TemplateName {
        &self.pointer.active().name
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
        let restored_name = pointer.active().name.clone();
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
