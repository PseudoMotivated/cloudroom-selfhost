use super::{GitRef, GitRepo, NonEmptyText, RequestId, SemVer};
use crate::StateError;
use serde::{Deserialize, Serialize};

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
