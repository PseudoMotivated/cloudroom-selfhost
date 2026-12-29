use super::{CandidateFailureStage, TemplateGeneration, TemplateRegistryState};
use crate::StateError;
use crate::update::{GitSha, NonEmptyText, RequestId, SemVer, TemplateName};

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
