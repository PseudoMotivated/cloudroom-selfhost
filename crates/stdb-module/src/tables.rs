use cloudroom_selfhost_protocol::{
    CloudCommandKind, CloudCommandState, DesiredSandboxState, EnvironmentLifecycle,
    InteractionState, LoopMode, LoopRunState, QueuedMessageState, RelayAction, RelayDeliveryState,
    SandboxLifecycle, ThreadLifecycleState,
};
use spacetimedb::ScheduleAt;

#[allow(unused_imports)]
use crate::reducers::run_scheduled_loop;

#[spacetimedb::table(accessor = config_entry, public)]
#[derive(Debug, Clone)]
pub struct ConfigEntry {
    #[primary_key]
    pub key: String,
    pub value_json: String,
    pub updated_at_ms: i64,
}

#[spacetimedb::table(accessor = env_secret, public)]
#[derive(Debug, Clone)]
pub struct EnvSecret {
    #[primary_key]
    pub key: String,
    pub value: String,
    pub updated_at_ms: i64,
}

#[spacetimedb::table(accessor = login_entry, public)]
#[derive(Debug, Clone)]
pub struct LoginEntry {
    #[primary_key]
    pub name: String,
    pub payload_json: String,
    pub updated_at_ms: i64,
}

/// Canonical LXC sandbox state. Invalid states such as a `Missing` or `Provisioning`
/// container carrying an active `session_id` are unrepresentable by construction.
#[spacetimedb::table(accessor = sandbox, public)]
#[derive(Debug, Clone)]
pub struct Sandbox {
    #[primary_key]
    pub thread_id: String,
    #[unique]
    pub sandbox_name: String,
    #[unique]
    pub store_id: String,
    pub core_port: u16,
    pub core_url: String,
    pub core_token: String,
    pub parent_thread_id: Option<String>,
    pub environment_id: Option<String>,
    pub secrets_json: Option<String>,
    pub allow_mac: bool,
    pub gpu_attached: bool,
    pub desired_state: DesiredSandboxState,
    pub lifecycle: SandboxLifecycle,
    pub generation: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[spacetimedb::table(accessor = history_chunk, public)]
#[derive(Debug, Clone)]
pub struct HistoryChunk {
    /// `"<store_id>/<session_id>/<first:020>-<last:020>.jsonl.gz"`
    #[primary_key]
    pub chunk_key: String,
    #[index(btree)]
    pub store_id: String,
    #[index(btree)]
    pub session_id: String,
    pub first_seq: u64,
    pub last_seq: u64,
    pub gzip_bytes: Vec<u8>,
    pub created_at_ms: i64,
}

/// Cross-sandbox relay delivery record. `Pending`/`Delivered` cannot hold error strings;
/// `Failed`/`TargetGone` must hold a reason; terminal states cannot transition again.
#[spacetimedb::table(accessor = relay_message, public)]
#[derive(Debug, Clone)]
pub struct RelayMessage {
    #[primary_key]
    #[auto_inc]
    pub id: u64,
    pub from_thread_id: String,
    #[index(btree)]
    pub to_thread_id: String,
    pub request_id: String,
    pub action: RelayAction,
    pub payload_json: String,
    pub delivery: RelayDeliveryState,
    pub created_at_ms: i64,
}

/// Automation loop configuration. `LoopMode` prevents `Active` with `interval_secs == 0`.
#[spacetimedb::table(accessor = automation_loop, public)]
#[derive(Debug, Clone)]
pub struct AutomationLoop {
    #[primary_key]
    pub loop_id: String,
    #[index(btree)]
    pub project_id: String,
    pub name: String,
    pub schedule_json: String,
    pub payload_json: String,
    pub mode: LoopMode,
    pub last_run_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[spacetimedb::table(accessor = loop_schedule, scheduled(run_scheduled_loop))]
#[derive(Debug, Clone)]
pub struct LoopSchedule {
    #[primary_key]
    #[auto_inc]
    pub scheduled_id: u64,
    pub scheduled_at: ScheduleAt,
    #[index(btree)]
    pub loop_id: String,
}

/// Outbox row for each scheduled loop firing. `LoopRunState` enforces the exact transition
/// graph `Pending -> Dispatched | Skipped | Failed`, `Dispatched -> Done | Failed`.
#[spacetimedb::table(accessor = loop_run_outbox, public)]
#[derive(Debug, Clone)]
pub struct LoopRunOutbox {
    #[primary_key]
    #[auto_inc]
    pub id: u64,
    #[index(btree)]
    pub loop_id: String,
    pub fired_at_ms: i64,
    pub state: LoopRunState,
}

#[spacetimedb::table(accessor = diagnostic_log, public)]
#[derive(Debug, Clone)]
pub struct DiagnosticLog {
    #[primary_key]
    #[auto_inc]
    pub id: u64,
    #[index(btree)]
    pub store_id: String,
    pub kind: String,
    pub payload_json: String,
    pub created_at_ms: i64,
}

// Phase-2-ready tables (synced live by plugin/).

#[spacetimedb::table(accessor = project, public)]
#[derive(Debug, Clone)]
pub struct Project {
    #[primary_key]
    pub id: String,
    pub name: String,
    pub repo_url: Option<String>,
    pub default_branch: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[spacetimedb::table(accessor = thread_row, public)]
#[derive(Debug, Clone)]
pub struct ThreadRow {
    #[primary_key]
    pub id: String,
    #[index(btree)]
    pub project_id: String,
    pub title: Option<String>,
    pub status: ThreadLifecycleState,
    pub parent_thread_id: Option<String>,
    pub sandbox_thread_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[spacetimedb::table(accessor = thread_event, public)]
#[derive(Debug, Clone)]
pub struct ThreadEvent {
    #[primary_key]
    #[auto_inc]
    pub id: u64,
    #[index(btree)]
    pub thread_id: String,
    pub sequence: u64,
    pub kind: String,
    pub payload_json: String,
    pub created_at_ms: i64,
}

// Phase-2A consolidated SQLite domain tables (explicit compile-time state machines).

#[spacetimedb::table(accessor = environment_row, public)]
#[derive(Debug, Clone)]
pub struct EnvironmentRow {
    #[primary_key]
    pub id: String,
    #[index(btree)]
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

#[spacetimedb::table(accessor = queued_message, public)]
#[derive(Debug, Clone)]
pub struct QueuedMessageRow {
    #[primary_key]
    pub id: String,
    #[index(btree)]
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

#[spacetimedb::table(accessor = pending_interaction, public)]
#[derive(Debug, Clone)]
pub struct PendingInteractionRow {
    #[primary_key]
    pub id: String,
    #[index(btree)]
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

#[spacetimedb::table(accessor = cloud_command, public)]
#[derive(Debug, Clone)]
pub struct CloudCommandRow {
    #[primary_key]
    pub id: String,
    #[index(btree)]
    pub thread_id: String,
    pub kind: CloudCommandKind,
    pub input_json: String,
    pub state: CloudCommandState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}
