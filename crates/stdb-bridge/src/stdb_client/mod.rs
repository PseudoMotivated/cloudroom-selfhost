mod sats;
mod store_impl;

use self::sats::parse_sql_rows;
pub use self::sats::{now_ms, parse_sats_bytes, unix_ms_to_iso8601};
use cloudroom_lxc_driver::BoxFuture;
pub use cloudroom_selfhost_protocol::{
    CloudCommandKind, CloudCommandState, DesiredSandboxState, EnvironmentLifecycle,
    InteractionState, LoopMode, LoopRunState, QueuedMessageState, RelayAction, RelayDeliveryState,
    SandboxLifecycle, SandboxPort, StateError, ThreadLifecycleState, parse_sats_opt, sats_opt,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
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

pub trait StateStore: Send + Sync {
    fn get_config(&self, key: &str) -> BoxFuture<'_, Result<Option<String>, StoreError>>;
    fn set_config(&self, key: &str, value_json: &str) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_env_secrets(&self) -> BoxFuture<'_, Result<BTreeMap<String, String>, StoreError>>;
    fn set_env_secret(&self, key: &str, value: &str) -> BoxFuture<'_, Result<(), StoreError>>;
    fn delete_env_secret(&self, key: &str) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_logins(&self) -> BoxFuture<'_, Result<BTreeMap<String, Value>, StoreError>>;
    fn set_login(&self, name: &str, payload_json: &str) -> BoxFuture<'_, Result<(), StoreError>>;
    fn delete_login(&self, name: &str) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_sandboxes(&self) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>>;
    fn get_sandbox(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>>;
    fn get_sandbox_by_store(
        &self,
        store_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>>;
    fn list_children(
        &self,
        parent_thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>>;
    fn upsert_sandbox(
        &self,
        record: SandboxRecord,
    ) -> BoxFuture<'_, Result<SandboxRecord, StoreError>>;
    fn update_sandbox_state(
        &self,
        thread_id: &str,
        desired_state: DesiredSandboxState,
        lifecycle: SandboxLifecycle,
    ) -> BoxFuture<'_, Result<(), StoreError>>;
    fn delete_sandbox(&self, thread_id: &str) -> BoxFuture<'_, Result<bool, StoreError>>;

    fn put_history_chunk(
        &self,
        chunk: HistoryChunk,
        if_none_match_star: bool,
    ) -> BoxFuture<'_, Result<(), StoreError>>;
    fn list_history_chunks(
        &self,
        store_id: &str,
        session_id: &str,
    ) -> BoxFuture<'_, Result<Vec<HistoryChunk>, StoreError>>;

    fn enqueue_relay(
        &self,
        from_thread_id: &str,
        to_thread_id: &str,
        request_id: &str,
        action: RelayAction,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<Option<u64>, StoreError>>;
    fn ack_relay(
        &self,
        id: u64,
        delivery: RelayDeliveryState,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_loops(&self) -> BoxFuture<'_, Result<Vec<LoopRecord>, StoreError>>;
    fn get_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<Option<LoopRecord>, StoreError>>;
    fn upsert_loop(&self, record: LoopRecord) -> BoxFuture<'_, Result<LoopRecord, StoreError>>;
    fn delete_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<bool, StoreError>>;

    fn list_pending_loop_runs(&self) -> BoxFuture<'_, Result<Vec<LoopOutboxItem>, StoreError>>;
    fn ack_loop_run(
        &self,
        id: u64,
        next_state: LoopRunState,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn append_diagnostic(
        &self,
        store_id: &str,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StoreError>>;
    fn upsert_project(&self, record: ProjectRecord) -> BoxFuture<'_, Result<(), StoreError>>;
    fn list_threads(&self) -> BoxFuture<'_, Result<Vec<ThreadRowRecord>, StoreError>>;
    fn upsert_thread_row(&self, record: ThreadRowRecord) -> BoxFuture<'_, Result<(), StoreError>>;
    fn list_thread_events(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<ThreadEventRecord>, StoreError>>;
    fn append_thread_event(
        &self,
        thread_id: &str,
        sequence: u64,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_environments(&self) -> BoxFuture<'_, Result<Vec<EnvironmentRowRecord>, StoreError>>;
    fn upsert_environment(
        &self,
        record: EnvironmentRowRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_queued_messages(&self) -> BoxFuture<'_, Result<Vec<QueuedMessageRecord>, StoreError>>;
    fn upsert_queued_message(
        &self,
        record: QueuedMessageRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_interactions(&self)
    -> BoxFuture<'_, Result<Vec<PendingInteractionRecord>, StoreError>>;
    fn upsert_interaction(
        &self,
        record: PendingInteractionRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    fn list_cloud_commands(&self) -> BoxFuture<'_, Result<Vec<CloudCommandRecord>, StoreError>>;
    fn upsert_cloud_command(
        &self,
        record: CloudCommandRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>>;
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
