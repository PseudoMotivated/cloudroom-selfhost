use super::{
    GitRef, GitRepo, NonEmptyText, RequestId, UpdateOperationKind, UpdateResult, UpdateResultStatus,
};
use serde::{Deserialize, Serialize};

pub const AUTO_UPDATE_STATE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PendingAutoUpdate {
    pub request_id: RequestId,
    pub tag: GitRef,
    pub queued_at: NonEmptyText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct AutoUpdateState {
    pub schema_version: u32,
    pub repo: GitRepo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<NonEmptyText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<NonEmptyText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_seen_tag: Option<GitRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_tag: Option<GitRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_tag: Option<GitRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<NonEmptyText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingAutoUpdate>,
}

impl AutoUpdateState {
    #[must_use]
    pub fn new(repo: GitRepo) -> Self {
        Self {
            schema_version: AUTO_UPDATE_STATE_SCHEMA_VERSION,
            repo,
            etag: None,
            last_checked_at: None,
            latest_seen_tag: None,
            applied_tag: None,
            failed_tag: None,
            last_error: None,
            pending: None,
        }
    }

    pub fn reconcile_result(&mut self, result: &UpdateResult) -> bool {
        if let Some(pending) = self.pending.clone()
            && pending.request_id == result.id
        {
            match result.status {
                UpdateResultStatus::Ok => {
                    self.applied_tag = Some(pending.tag);
                    self.failed_tag = None;
                    self.last_error = None;
                }
                UpdateResultStatus::Error => {
                    self.failed_tag = Some(pending.tag);
                    self.last_error = Some(result.message.clone());
                }
            }
            self.pending = None;
            return true;
        }

        if result.status == UpdateResultStatus::Ok
            && result.source == UpdateOperationKind::InfraApply
            && result.repo == self.repo
            && let Some(tag) = result.git_ref.as_ref()
            && tag.as_str() != "latest"
            && self.applied_tag.as_ref() != Some(tag)
        {
            self.applied_tag = Some(tag.clone());
            if self.failed_tag.as_ref() == Some(tag) {
                self.failed_tag = None;
                self.last_error = None;
            }
            return true;
        }

        false
    }

    #[must_use]
    pub fn should_queue(&self, latest_tag: &GitRef) -> bool {
        self.pending.is_none()
            && self.applied_tag.as_ref() != Some(latest_tag)
            && self.failed_tag.as_ref() != Some(latest_tag)
    }
}
