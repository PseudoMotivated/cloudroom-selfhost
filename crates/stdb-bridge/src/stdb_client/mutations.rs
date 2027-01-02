use super::sats::row_u64;
use super::{
    CloudCommandRecord, DesiredSandboxState, EnvironmentRowRecord, HistoryChunk, LoopRecord,
    LoopRunState, MachineLifecycle, PendingInteractionRecord, ProjectRecord, QueuedMessageRecord,
    RelayAction, RelayDeliveryState, SandboxLifecycle, SandboxMachineRecord, SandboxRecord,
    SpacetimeStore, StoreError, ThreadRowRecord, sats_opt, sql_quote,
};
use serde_json::json;

impl SpacetimeStore {
    pub async fn set_config(&self, key: &str, value_json: &str) -> Result<(), StoreError> {
        self.call_reducer("set_config", json!([key, value_json]))
            .await?;
        Ok(())
    }

    pub async fn delete_config(&self, key: &str) -> Result<(), StoreError> {
        self.call_reducer("delete_config", json!([key])).await?;
        Ok(())
    }

    pub async fn set_env_secret(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.call_reducer("set_env_secret", json!([key, value]))
            .await?;
        Ok(())
    }

    pub async fn delete_env_secret(&self, key: &str) -> Result<(), StoreError> {
        self.call_reducer("delete_env_secret", json!([key])).await?;
        Ok(())
    }

    pub async fn set_login(&self, name: &str, payload_json: &str) -> Result<(), StoreError> {
        self.call_reducer("set_login", json!([name, payload_json]))
            .await?;
        Ok(())
    }

    pub async fn delete_login(&self, name: &str) -> Result<(), StoreError> {
        self.call_reducer("delete_login", json!([name])).await?;
        Ok(())
    }

    pub async fn upsert_sandbox(&self, record: SandboxRecord) -> Result<SandboxRecord, StoreError> {
        let secrets_json = record
            .access
            .keys()
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let args = json!([
            record.thread_id,
            record.sandbox_name,
            record.store_id,
            record.core_port.get(),
            record.core_url,
            record.core_token,
            sats_opt(record.parent_thread_id.clone()),
            sats_opt(record.access.environment()),
            sats_opt(secrets_json),
            record.access.mac(),
            record.gpu_attached,
            record.desired_state.to_sats_json(),
            record.lifecycle.to_sats_json(),
            record.generation,
        ]);
        self.call_reducer("upsert_sandbox", args).await?;
        Ok(record)
    }

    pub async fn update_sandbox_state(
        &self,
        thread_id: &str,
        desired_state: DesiredSandboxState,
        lifecycle: SandboxLifecycle,
    ) -> Result<(), StoreError> {
        let args = json!([
            thread_id,
            desired_state.to_sats_json(),
            lifecycle.to_sats_json()
        ]);
        self.call_reducer("update_sandbox_state", args).await?;
        Ok(())
    }

    pub async fn delete_sandbox(&self, thread_id: &str) -> Result<bool, StoreError> {
        let existed = self.get_sandbox(thread_id).await?.is_some();
        if existed {
            self.call_reducer("delete_sandbox", json!([thread_id]))
                .await?;
        }
        Ok(existed)
    }

    pub async fn put_history_chunk(
        &self,
        chunk: HistoryChunk,
        if_none_match_star: bool,
    ) -> Result<(), StoreError> {
        let args = json!([
            chunk.chunk_key,
            chunk.store_id,
            chunk.session_id,
            chunk.first_seq,
            chunk.last_seq,
            chunk.gzip_bytes,
            if_none_match_star,
        ]);
        self.call_reducer("put_history_chunk", args).await?;
        Ok(())
    }

    pub async fn enqueue_relay(
        &self,
        from_thread_id: &str,
        to_thread_id: &str,
        request_id: &str,
        action: RelayAction,
        payload_json: &str,
    ) -> Result<Option<u64>, StoreError> {
        self.call_reducer(
            "enqueue_relay",
            json!([
                from_thread_id,
                to_thread_id,
                request_id,
                action.to_sats_json(),
                payload_json
            ]),
        )
        .await?;
        let query = format!(
            "SELECT id FROM relay_message WHERE request_id = {}",
            sql_quote(request_id)
        );
        let rows = self.sql(&query).await?;
        Ok(rows.iter().filter_map(|r| row_u64(r, "id")).max())
    }

    pub async fn ack_relay(
        &self,
        id: u64,
        delivery: RelayDeliveryState,
    ) -> Result<(), StoreError> {
        self.call_reducer("ack_relay", json!([id, delivery.to_sats_json()]))
            .await?;
        Ok(())
    }

    pub async fn upsert_loop(&self, record: LoopRecord) -> Result<LoopRecord, StoreError> {
        record.mode.validate()?;
        let schedule_json = serde_json::to_string(&record.schedule)?;
        let payload_json = serde_json::to_string(&record.payload)?;
        let args = json!([
            record.id,
            record.project_id,
            record.name,
            schedule_json,
            payload_json,
            record.mode.to_sats_json(),
        ]);
        self.call_reducer("upsert_loop", args).await?;
        Ok(record)
    }

    pub async fn delete_loop(&self, loop_id: &str) -> Result<bool, StoreError> {
        let existed = self.get_loop(loop_id).await?.is_some();
        if existed {
            self.call_reducer("delete_loop", json!([loop_id])).await?;
        }
        Ok(existed)
    }

    pub async fn trigger_loop_now(&self, loop_id: &str) -> Result<(), StoreError> {
        self.call_reducer("trigger_loop_now", json!([loop_id]))
            .await?;
        Ok(())
    }

    pub async fn ack_loop_run(&self, id: u64, next_state: LoopRunState) -> Result<(), StoreError> {
        self.call_reducer("ack_loop_run", json!([id, next_state.to_sats_json()]))
            .await?;
        Ok(())
    }

    pub async fn append_diagnostic(
        &self,
        store_id: &str,
        kind: &str,
        payload_json: &str,
    ) -> Result<(), StoreError> {
        self.call_reducer("append_diagnostic", json!([store_id, kind, payload_json]))
            .await?;
        Ok(())
    }

    pub async fn upsert_project(&self, record: ProjectRecord) -> Result<(), StoreError> {
        self.call_reducer(
            "upsert_project",
            json!([
                record.id,
                record.name,
                sats_opt(record.repo_url),
                sats_opt(record.default_branch)
            ]),
        )
        .await?;
        Ok(())
    }

    pub async fn upsert_thread_row(&self, record: ThreadRowRecord) -> Result<(), StoreError> {
        self.call_reducer(
            "upsert_thread_row",
            json!([
                record.id,
                record.project_id,
                sats_opt(record.title),
                record.status.to_sats_json(),
                sats_opt(record.parent_thread_id),
                sats_opt(record.sandbox_thread_id)
            ]),
        )
        .await?;
        Ok(())
    }

    pub async fn append_thread_event(
        &self,
        thread_id: &str,
        sequence: u64,
        kind: &str,
        payload_json: &str,
    ) -> Result<(), StoreError> {
        self.call_reducer(
            "append_thread_event",
            json!([thread_id, sequence, kind, payload_json]),
        )
        .await?;
        Ok(())
    }

    pub async fn upsert_environment(&self, record: EnvironmentRowRecord) -> Result<(), StoreError> {
        record.lifecycle.validate()?;
        self.call_reducer(
            "upsert_environment",
            json!([
                record.id,
                record.project_id,
                record.host_id,
                sats_opt(record.name),
                sats_opt(record.branch_name),
                record.is_worktree,
                sats_opt(record.owner_thread_id),
                record.lifecycle.to_sats_json()
            ]),
        )
        .await?;
        Ok(())
    }

    pub async fn upsert_queued_message(
        &self,
        record: QueuedMessageRecord,
    ) -> Result<(), StoreError> {
        record.state.validate()?;
        self.call_reducer(
            "upsert_queued_message",
            json!([
                record.id,
                record.thread_id,
                record.content,
                sats_opt(record.sender_thread_id),
                record.model,
                record.sort_key,
                sats_opt(record.send_at_ms),
                record.state.to_sats_json()
            ]),
        )
        .await?;
        Ok(())
    }

    pub async fn upsert_interaction(
        &self,
        record: PendingInteractionRecord,
    ) -> Result<(), StoreError> {
        record.state.validate()?;
        self.call_reducer(
            "upsert_interaction",
            json!([
                record.id,
                record.thread_id,
                record.origin_kind,
                sats_opt(record.provider_id),
                sats_opt(record.plugin_id),
                record.payload_json,
                record.state.to_sats_json(),
                sats_opt(record.expires_at_ms)
            ]),
        )
        .await?;
        Ok(())
    }

    pub async fn upsert_cloud_command(&self, record: CloudCommandRecord) -> Result<(), StoreError> {
        record.state.validate()?;
        self.call_reducer(
            "upsert_cloud_command",
            json!([
                record.id,
                record.thread_id,
                record.kind.to_sats_json(),
                record.input_json,
                record.state.to_sats_json()
            ]),
        )
        .await?;
        Ok(())
    }

    pub async fn upsert_sandbox_machine(
        &self,
        record: SandboxMachineRecord,
    ) -> Result<SandboxMachineRecord, StoreError> {
        self.call_reducer(
            "upsert_sandbox_machine",
            json!([
                record.launch_key,
                record.sandbox_name,
                sats_opt(record.host_id.clone()),
                sats_opt(record.gate_token_hash.clone()),
                record.template_name,
                record.lifecycle.to_sats_json(),
            ]),
        )
        .await?;
        Ok(record)
    }

    pub async fn update_sandbox_machine_state(
        &self,
        launch_key: &str,
        lifecycle: MachineLifecycle,
    ) -> Result<(), StoreError> {
        self.call_reducer(
            "update_sandbox_machine_state",
            json!([launch_key, lifecycle.to_sats_json()]),
        )
        .await?;
        Ok(())
    }

    pub async fn set_sandbox_machine_grant(
        &self,
        launch_key: &str,
        host_id: Option<String>,
        gate_token_hash: Option<String>,
    ) -> Result<(), StoreError> {
        self.call_reducer(
            "set_sandbox_machine_grant",
            json!([launch_key, sats_opt(host_id), sats_opt(gate_token_hash)]),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_sandbox_machine(&self, launch_key: &str) -> Result<bool, StoreError> {
        let existed = self.get_sandbox_machine(launch_key).await?.is_some();
        if existed {
            self.call_reducer("delete_sandbox_machine", json!([launch_key]))
                .await?;
        }
        Ok(existed)
    }
}
