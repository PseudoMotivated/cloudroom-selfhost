use super::sats::{
    parse_optional_rows, row_str, row_to_chunk, row_to_cloud_command, row_to_env_secret,
    row_to_environment, row_to_interaction, row_to_login, row_to_loop, row_to_outbox,
    row_to_project, row_to_queued_message, row_to_sandbox, row_to_sandbox_machine, row_to_thread,
    row_to_thread_event,
};
use super::{
    CloudCommandRecord, EnvironmentRowRecord, HistoryChunk, LoopOutboxItem, LoopRecord,
    PendingInteractionRecord, ProjectRecord, QueuedMessageRecord, SandboxMachineRecord,
    SandboxRecord, SpacetimeStore, StoreError, ThreadEventRecord, ThreadRowRecord, sql_quote,
};
use serde_json::Value;
use std::collections::BTreeMap;

impl SpacetimeStore {
    pub async fn get_config(&self, key: &str) -> Result<Option<String>, StoreError> {
        let query = format!(
            "SELECT value_json FROM config_entry WHERE key = {}",
            sql_quote(key)
        );
        let rows = self.sql(&query).await?;
        rows.first()
            .map(|r| {
                row_str(r, "value_json")
                    .ok_or_else(|| StoreError::Decode("Missing configuration value".into()))
            })
            .transpose()
    }

    pub async fn list_env_secrets(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let rows = self.sql("SELECT key, value FROM env_secret").await?;
        Ok(rows.iter().filter_map(row_to_env_secret).collect())
    }

    pub async fn list_logins(&self) -> Result<BTreeMap<String, Value>, StoreError> {
        let rows = self
            .sql("SELECT name, payload_json FROM login_entry")
            .await?;
        rows.iter().map(row_to_login).collect()
    }

    pub async fn list_sandboxes(&self) -> Result<Vec<SandboxRecord>, StoreError> {
        let rows = self.sql("SELECT * FROM sandbox").await?;
        rows.iter().map(row_to_sandbox).collect()
    }

    pub async fn get_sandbox(&self, thread_id: &str) -> Result<Option<SandboxRecord>, StoreError> {
        let query = format!(
            "SELECT * FROM sandbox WHERE thread_id = {}",
            sql_quote(thread_id)
        );
        let rows = self.sql(&query).await?;
        rows.first().map(row_to_sandbox).transpose()
    }

    pub async fn get_sandbox_by_store(
        &self,
        store_id: &str,
    ) -> Result<Option<SandboxRecord>, StoreError> {
        let query = format!(
            "SELECT * FROM sandbox WHERE store_id = {}",
            sql_quote(store_id)
        );
        let rows = self.sql(&query).await?;
        rows.first().map(row_to_sandbox).transpose()
    }

    pub async fn list_children(
        &self,
        parent_thread_id: &str,
    ) -> Result<Vec<SandboxRecord>, StoreError> {
        let rows = self.sql("SELECT * FROM sandbox").await?;
        let mut out = Vec::new();
        for row in &rows {
            let rec = row_to_sandbox(row)?;
            if rec.parent_thread_id.as_deref() == Some(parent_thread_id) {
                out.push(rec);
            }
        }
        Ok(out)
    }

    pub async fn list_history_chunks(
        &self,
        store_id: &str,
        session_id: &str,
    ) -> Result<Vec<HistoryChunk>, StoreError> {
        let query = format!(
            "SELECT * FROM history_chunk WHERE store_id = {} AND session_id = {}",
            sql_quote(store_id),
            sql_quote(session_id)
        );
        let rows = self.sql(&query).await?;
        rows.iter().map(row_to_chunk).collect()
    }

    pub async fn list_history_chunks_by_store(
        &self,
        store_id: &str,
    ) -> Result<Vec<HistoryChunk>, StoreError> {
        let query = format!(
            "SELECT * FROM history_chunk WHERE store_id = {}",
            sql_quote(store_id)
        );
        let rows = self.sql(&query).await?;
        rows.iter().map(row_to_chunk).collect()
    }

    pub async fn list_loops(&self) -> Result<Vec<LoopRecord>, StoreError> {
        let rows = self.sql("SELECT * FROM automation_loop").await?;
        rows.iter().map(row_to_loop).collect()
    }

    pub async fn get_loop(&self, loop_id: &str) -> Result<Option<LoopRecord>, StoreError> {
        let query = format!(
            "SELECT * FROM automation_loop WHERE loop_id = {}",
            sql_quote(loop_id)
        );
        let rows = self.sql(&query).await?;
        rows.first().map(row_to_loop).transpose()
    }

    pub async fn list_loop_runs(&self, loop_id: &str) -> Result<Vec<LoopOutboxItem>, StoreError> {
        let query = format!(
            "SELECT * FROM loop_run_outbox WHERE loop_id = {}",
            sql_quote(loop_id)
        );
        let rows = self.sql(&query).await?;
        let mut out: Vec<LoopOutboxItem> = Vec::new();
        for row in &rows {
            out.push(row_to_outbox(row)?);
        }
        out.sort_by(|a, b| {
            b.fired_at_ms
                .cmp(&a.fired_at_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(out)
    }

    pub async fn list_pending_loop_runs(&self) -> Result<Vec<LoopOutboxItem>, StoreError> {
        let rows = self.sql("SELECT * FROM loop_run_outbox").await?;
        let mut out = Vec::new();
        for row in &rows {
            let item = row_to_outbox(row)?;
            if item.state.is_pending() {
                out.push(item);
            }
        }
        Ok(out)
    }

    pub async fn list_projects(&self) -> Result<Vec<ProjectRecord>, StoreError> {
        let rows = self
            .sql("SELECT id, name, repo_url, default_branch, created_at_ms, updated_at_ms FROM project")
            .await?;
        Ok(rows.iter().filter_map(row_to_project).collect())
    }

    pub async fn list_threads(&self) -> Result<Vec<ThreadRowRecord>, StoreError> {
        let rows = self
            .sql("SELECT id, project_id, title, status, parent_thread_id, sandbox_thread_id, created_at_ms, updated_at_ms FROM thread_row")
            .await?;
        parse_optional_rows(&rows, row_to_thread)
    }

    pub async fn list_thread_events(
        &self,
        thread_id: &str,
    ) -> Result<Vec<ThreadEventRecord>, StoreError> {
        let query = format!(
            "SELECT id, thread_id, sequence, kind, payload_json, created_at_ms FROM thread_event WHERE thread_id = {}",
            sql_quote(thread_id)
        );
        let rows = self.sql(&query).await?;
        let mut out: Vec<_> = rows
            .iter()
            .filter_map(|row| row_to_thread_event(row, thread_id))
            .collect();
        out.sort_by_key(|event| event.sequence);
        Ok(out)
    }

    pub async fn list_environments(&self) -> Result<Vec<EnvironmentRowRecord>, StoreError> {
        let rows = self
            .sql("SELECT id, project_id, host_id, name, branch_name, is_worktree, owner_thread_id, lifecycle, created_at_ms, updated_at_ms FROM environment_row")
            .await?;
        parse_optional_rows(&rows, row_to_environment)
    }

    pub async fn list_queued_messages(&self) -> Result<Vec<QueuedMessageRecord>, StoreError> {
        let rows = self
            .sql("SELECT id, thread_id, content, sender_thread_id, model, sort_key, send_at_ms, state, created_at_ms, updated_at_ms FROM queued_message")
            .await?;
        parse_optional_rows(&rows, row_to_queued_message)
    }

    pub async fn list_interactions(&self) -> Result<Vec<PendingInteractionRecord>, StoreError> {
        let rows = self
            .sql("SELECT id, thread_id, origin_kind, provider_id, plugin_id, payload_json, state, expires_at_ms, created_at_ms, updated_at_ms FROM pending_interaction")
            .await?;
        parse_optional_rows(&rows, row_to_interaction)
    }

    pub async fn list_cloud_commands(&self) -> Result<Vec<CloudCommandRecord>, StoreError> {
        let rows = self
            .sql("SELECT id, thread_id, kind, input_json, state, created_at_ms, updated_at_ms FROM cloud_command")
            .await?;
        parse_optional_rows(&rows, row_to_cloud_command)
    }

    pub async fn list_sandbox_machines(&self) -> Result<Vec<SandboxMachineRecord>, StoreError> {
        let rows = self.sql("SELECT * FROM sandbox_machine").await?;
        rows.iter().map(row_to_sandbox_machine).collect()
    }

    pub async fn get_sandbox_machine(
        &self,
        launch_key: &str,
    ) -> Result<Option<SandboxMachineRecord>, StoreError> {
        let query = format!(
            "SELECT * FROM sandbox_machine WHERE launch_key = {}",
            sql_quote(launch_key)
        );
        let rows = self.sql(&query).await?;
        rows.first().map(row_to_sandbox_machine).transpose()
    }

    pub async fn get_sandbox_machine_by_name(
        &self,
        sandbox_name: &str,
    ) -> Result<Option<SandboxMachineRecord>, StoreError> {
        let query = format!(
            "SELECT * FROM sandbox_machine WHERE sandbox_name = {}",
            sql_quote(sandbox_name)
        );
        let rows = self.sql(&query).await?;
        rows.first().map(row_to_sandbox_machine).transpose()
    }

    pub async fn get_sandbox_machine_by_host(
        &self,
        host_id: &str,
    ) -> Result<Option<SandboxMachineRecord>, StoreError> {
        let machines = self.list_sandbox_machines().await?;
        Ok(machines
            .into_iter()
            .find(|machine| machine.host_id.as_deref() == Some(host_id)))
    }
}
