mod mutations;
mod queries;
mod sats;

use self::sats::parse_sql_rows;
pub use self::sats::{now_ms, parse_sats_bytes, unix_ms_to_iso8601};
pub use cloudroom_selfhost_protocol::{
    CloudCommandKind, CloudCommandState, DesiredSandboxState, EnvironmentLifecycle,
    InteractionState, LoopMode, LoopRunState, MachineLifecycle, QueuedMessageState, RelayAction,
    RelayDeliveryState, SandboxLifecycle, SandboxPort, StateError, ThreadLifecycleState,
    parse_sats_opt, sats_opt,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("chunk_exists: {0}")]
    ChunkExists(String),
    #[error("state transition error: {0}")]
    InvalidState(#[from] StateError),
    #[error("http error talking to SpacetimeDB: {0}")]
    Http(#[from] reqwest::Error),
    #[error("SpacetimeDB returned status {status}: {body}")]
    Remote { status: u16, body: String },
    #[error("SpacetimeDB response decode error: {0}")]
    Decode(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SandboxRecord {
    pub thread_id: String,
    pub sandbox_name: String,
    pub store_id: String,
    pub core_port: SandboxPort,
    pub core_url: String,
    pub core_token: String,
    pub parent_thread_id: Option<String>,
    pub environment_id: Option<String>,
    pub secrets: Option<Vec<String>>,
    pub allow_mac: bool,
    pub gpu_attached: bool,
    pub desired_state: DesiredSandboxState,
    pub lifecycle: SandboxLifecycle,
    pub generation: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl SandboxRecord {
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.lifecycle.session_id()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryChunk {
    pub chunk_key: String,
    pub store_id: String,
    pub session_id: String,
    pub first_seq: u64,
    pub last_seq: u64,
    pub gzip_bytes: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoopRecord {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub schedule: Map<String, Value>,
    pub payload: Map<String, Value>,
    pub mode: LoopMode,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub last_run_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LoopOutboxItem {
    pub id: u64,
    pub loop_id: String,
    pub fired_at_ms: i64,
    pub payload_json: String,
    pub state: LoopRunState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelayMessageRecord {
    pub id: u64,
    pub from_thread_id: String,
    pub to_thread_id: String,
    pub request_id: String,
    pub action: RelayAction,
    pub payload_json: String,
    pub delivery: RelayDeliveryState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub repo_url: Option<String>,
    pub default_branch: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadRowRecord {
    pub id: String,
    pub project_id: String,
    pub title: Option<String>,
    pub status: ThreadLifecycleState,
    pub parent_thread_id: Option<String>,
    pub sandbox_thread_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadEventRecord {
    pub id: u64,
    pub thread_id: String,
    pub sequence: u64,
    pub kind: String,
    pub payload_json: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentRowRecord {
    pub id: String,
    pub project_id: String,
    pub host_id: String,
    pub name: Option<String>,
    pub branch_name: Option<String>,
    pub is_worktree: bool,
    pub owner_thread_id: Option<String>,
    pub lifecycle: EnvironmentLifecycle,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedMessageRecord {
    pub id: String,
    pub thread_id: String,
    pub content: String,
    pub sender_thread_id: Option<String>,
    pub model: String,
    pub sort_key: String,
    pub send_at_ms: Option<i64>,
    pub state: QueuedMessageState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingInteractionRecord {
    pub id: String,
    pub thread_id: String,
    pub origin_kind: String,
    pub provider_id: Option<String>,
    pub plugin_id: Option<String>,
    pub payload_json: String,
    pub state: InteractionState,
    pub expires_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudCommandRecord {
    pub id: String,
    pub thread_id: String,
    pub kind: CloudCommandKind,
    pub input_json: String,
    pub state: CloudCommandState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SandboxMachineRecord {
    pub launch_key: String,
    pub sandbox_name: String,
    pub host_id: Option<String>,
    pub gate_token_hash: Option<String>,
    pub template_name: String,
    pub lifecycle: MachineLifecycle,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

pub fn sql_escape(input: &str) -> String {
    input.replace('\'', "''")
}

pub fn sql_quote(input: &str) -> String {
    format!("'{}'", sql_escape(input))
}

#[derive(Clone)]
pub struct SpacetimeStore {
    client: reqwest::Client,
    base_url: String,
    db: String,
    token: Option<String>,
}

impl SpacetimeStore {
    pub fn new(
        base_url: impl Into<String>,
        db: impl Into<String>,
        token: Option<String>,
        client: reqwest::Client,
    ) -> Self {
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            db: db.into(),
            token: token.filter(|t| !t.trim().is_empty()),
        }
    }

    fn apply_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.token {
            Some(token) => req.bearer_auth(token),
            None => req,
        }
    }

    pub async fn sql(&self, query: &str) -> Result<Vec<HashMap<String, Value>>, StoreError> {
        let url = format!("{}/v1/database/{}/sql", self.base_url, self.db);
        let resp = self
            .apply_auth(self.client.post(url))
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .body(query.to_owned())
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(StoreError::Remote {
                status: status.as_u16(),
                body: text,
            });
        }
        let value: Value = serde_json::from_str(&text)?;
        parse_sql_rows(&value)
    }

    pub async fn call_reducer(&self, name: &str, args: Value) -> Result<String, StoreError> {
        let url = format!("{}/v1/database/{}/call/{name}", self.base_url, self.db);
        let resp = self
            .apply_auth(self.client.post(url))
            .json(&args)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            if text.contains("chunk_exists") {
                return Err(StoreError::ChunkExists(text));
            }
            return Err(StoreError::Remote {
                status: status.as_u16(),
                body: text,
            });
        }
        Ok(text)
    }
}
