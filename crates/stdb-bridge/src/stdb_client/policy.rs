use super::{SandboxRecord, SpacetimeStore};
use cloudroom_selfhost_protocol::credentials::Access;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ThreadPolicy {
    pub access: Access,
    pub parent: Option<String>,
    pub store: String,
    pub session: Option<String>,
    pub generation: u64,
}

impl SpacetimeStore {
    pub(crate) async fn remember(&self, rec: &SandboxRecord) -> Result<(), String> {
        let policy = ThreadPolicy {
            access: rec.access.clone(),
            parent: rec.parent_thread_id.clone(),
            store: rec.store_id.clone(),
            session: rec.session_id().map(str::to_owned),
            generation: rec.generation,
        };
        self.set_config(
            &format!("thread-policy.v1.{}", rec.thread_id),
            &json!(policy).to_string(),
        )
        .await
        .map_err(|e| e.to_string())
    }

    pub(crate) async fn policy(&self, thread: &str) -> Result<Option<ThreadPolicy>, String> {
        self.get_config(&format!("thread-policy.v1.{thread}"))
            .await
            .map_err(|e| e.to_string())?
            .map(|s| {
                serde_json::from_str::<Option<ThreadPolicy>>(&s)
                    .map_err(|_| "Invalid thread policy".to_owned())
            })
            .transpose()
            .map(Option::flatten)
    }

    pub(crate) async fn machine_access(&self, key: &str) -> Result<Access, String> {
        let raw = self
            .get_config(&format!("machine-policy.v1.{key}"))
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Missing machine policy for {key}"))?;
        serde_json::from_str(&raw).map_err(|_| "Invalid machine policy".into())
    }

    pub(crate) async fn save_machine_access(&self, key: &str, access: &Access) -> Result<(), String> {
        self.set_config(
            &format!("machine-policy.v1.{key}"),
            &json!(access).to_string(),
        )
        .await
        .map_err(|e| e.to_string())
    }
}
