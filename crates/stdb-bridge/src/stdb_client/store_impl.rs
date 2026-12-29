use super::sats::{
    parse_optional_rows, row_str, row_to_chunk, row_to_cloud_command, row_to_env_secret,
    row_to_environment, row_to_interaction, row_to_login, row_to_loop, row_to_outbox,
    row_to_project, row_to_queued_message, row_to_sandbox, row_to_thread, row_to_thread_event,
    row_u64,
};
use super::{
    CloudCommandRecord, DesiredSandboxState, EnvironmentRowRecord, HistoryChunk, LoopOutboxItem,
    LoopRecord, LoopRunState, PendingInteractionRecord, ProjectRecord, QueuedMessageRecord,
    RelayAction, RelayDeliveryState, SandboxLifecycle, SandboxRecord, SpacetimeStore, StateStore,
    StoreError, ThreadEventRecord, ThreadRowRecord, sats_opt, sql_quote,
};
use cloudroom_lxc_driver::BoxFuture;
use serde_json::{Value, json};
use std::collections::BTreeMap;

impl StateStore for SpacetimeStore {
    fn get_config(&self, key: &str) -> BoxFuture<'_, Result<Option<String>, StoreError>> {
        let key = key.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT value_json FROM config_entry WHERE key = {}",
                sql_quote(&key)
            );
            let rows = self.sql(&query).await?;
            Ok(rows.first().and_then(|r| row_str(r, "value_json")))
        })
    }

    fn list_env_secrets(&self) -> BoxFuture<'_, Result<BTreeMap<String, String>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT key, value FROM env_secret").await?;
            Ok(rows.iter().filter_map(row_to_env_secret).collect())
        })
    }

    fn list_logins(&self) -> BoxFuture<'_, Result<BTreeMap<String, Value>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT name, payload_json FROM login_entry")
                .await?;
            Ok(rows.iter().filter_map(row_to_login).collect())
        })
    }

    fn list_sandboxes(&self) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM sandbox").await?;
            rows.iter().map(row_to_sandbox).collect()
        })
    }

    fn get_sandbox(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM sandbox WHERE thread_id = {}",
                sql_quote(&thread_id)
            );
            let rows = self.sql(&query).await?;
            rows.first().map(row_to_sandbox).transpose()
        })
    }

    fn get_sandbox_by_store(
        &self,
        store_id: &str,
    ) -> BoxFuture<'_, Result<Option<SandboxRecord>, StoreError>> {
        let store_id = store_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM sandbox WHERE store_id = {}",
                sql_quote(&store_id)
            );
            let rows = self.sql(&query).await?;
            rows.first().map(row_to_sandbox).transpose()
        })
    }

    fn list_children(
        &self,
        parent_thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<SandboxRecord>, StoreError>> {
        let parent_thread_id = parent_thread_id.to_owned();
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM sandbox").await?;
            let mut out = Vec::new();
            for row in &rows {
                let rec = row_to_sandbox(row)?;
                if rec.parent_thread_id.as_deref() == Some(parent_thread_id.as_str()) {
                    out.push(rec);
                }
            }
            Ok(out)
        })
    }

    fn list_history_chunks(
        &self,
        store_id: &str,
        session_id: &str,
    ) -> BoxFuture<'_, Result<Vec<HistoryChunk>, StoreError>> {
        let store_id = store_id.to_owned();
        let session_id = session_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM history_chunk WHERE store_id = {} AND session_id = {}",
                sql_quote(&store_id),
                sql_quote(&session_id)
            );
            let rows = self.sql(&query).await?;
            rows.iter().map(row_to_chunk).collect()
        })
    }

    fn list_loops(&self) -> BoxFuture<'_, Result<Vec<LoopRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM automation_loop").await?;
            rows.iter().map(row_to_loop).collect()
        })
    }

    fn get_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<Option<LoopRecord>, StoreError>> {
        let loop_id = loop_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT * FROM automation_loop WHERE loop_id = {}",
                sql_quote(&loop_id)
            );
            let rows = self.sql(&query).await?;
            rows.first().map(row_to_loop).transpose()
        })
    }

    fn list_pending_loop_runs(&self) -> BoxFuture<'_, Result<Vec<LoopOutboxItem>, StoreError>> {
        Box::pin(async move {
            let rows = self.sql("SELECT * FROM loop_run_outbox").await?;
            let mut out = Vec::new();
            for row in &rows {
                let item = row_to_outbox(row)?;
                if item.state.is_pending() {
                    out.push(item);
                }
            }
            Ok(out)
        })
    }

    fn list_projects(&self) -> BoxFuture<'_, Result<Vec<ProjectRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, name, repo_url, default_branch, created_at_ms, updated_at_ms FROM project")
                .await?;
            Ok(rows.iter().filter_map(row_to_project).collect())
        })
    }

    fn list_threads(&self) -> BoxFuture<'_, Result<Vec<ThreadRowRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, project_id, title, status, parent_thread_id, sandbox_thread_id, created_at_ms, updated_at_ms FROM thread_row")
                .await?;
            parse_optional_rows(&rows, row_to_thread)
        })
    }

    fn list_thread_events(
        &self,
        thread_id: &str,
    ) -> BoxFuture<'_, Result<Vec<ThreadEventRecord>, StoreError>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let query = format!(
                "SELECT id, thread_id, sequence, kind, payload_json, created_at_ms FROM thread_event WHERE thread_id = {}",
                sql_quote(&thread_id)
            );
            let rows = self.sql(&query).await?;
            let mut out: Vec<_> = rows
                .iter()
                .filter_map(|row| row_to_thread_event(row, &thread_id))
                .collect();
            out.sort_by_key(|event| event.sequence);
            Ok(out)
        })
    }

    fn list_environments(&self) -> BoxFuture<'_, Result<Vec<EnvironmentRowRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, project_id, host_id, name, branch_name, is_worktree, owner_thread_id, lifecycle, created_at_ms, updated_at_ms FROM environment_row")
                .await?;
            parse_optional_rows(&rows, row_to_environment)
        })
    }

    fn list_queued_messages(&self) -> BoxFuture<'_, Result<Vec<QueuedMessageRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, thread_id, content, sender_thread_id, model, sort_key, send_at_ms, state, created_at_ms, updated_at_ms FROM queued_message")
                .await?;
            parse_optional_rows(&rows, row_to_queued_message)
        })
    }

    fn list_interactions(
        &self,
    ) -> BoxFuture<'_, Result<Vec<PendingInteractionRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, thread_id, origin_kind, provider_id, plugin_id, payload_json, state, expires_at_ms, created_at_ms, updated_at_ms FROM pending_interaction")
                .await?;
            parse_optional_rows(&rows, row_to_interaction)
        })
    }

    fn list_cloud_commands(&self) -> BoxFuture<'_, Result<Vec<CloudCommandRecord>, StoreError>> {
        Box::pin(async move {
            let rows = self
                .sql("SELECT id, thread_id, kind, input_json, state, created_at_ms, updated_at_ms FROM cloud_command")
                .await?;
            parse_optional_rows(&rows, row_to_cloud_command)
        })
    }

    fn set_config(&self, key: &str, value_json: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let key = key.to_owned();
        let value_json = value_json.to_owned();
        Box::pin(async move {
            self.call_reducer("set_config", json!([key, value_json]))
                .await?;
            Ok(())
        })
    }

    fn set_env_secret(&self, key: &str, value: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let key = key.to_owned();
        let value = value.to_owned();
        Box::pin(async move {
            self.call_reducer("set_env_secret", json!([key, value]))
                .await?;
            Ok(())
        })
    }

    fn delete_env_secret(&self, key: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let key = key.to_owned();
        Box::pin(async move {
            self.call_reducer("delete_env_secret", json!([key])).await?;
            Ok(())
        })
    }

    fn set_login(&self, name: &str, payload_json: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let name = name.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
            self.call_reducer("set_login", json!([name, payload_json]))
                .await?;
            Ok(())
        })
    }

    fn delete_login(&self, name: &str) -> BoxFuture<'_, Result<(), StoreError>> {
        let name = name.to_owned();
        Box::pin(async move {
            self.call_reducer("delete_login", json!([name])).await?;
            Ok(())
        })
    }

    fn upsert_sandbox(
        &self,
        record: SandboxRecord,
    ) -> BoxFuture<'_, Result<SandboxRecord, StoreError>> {
        Box::pin(async move {
            let secrets_json = record
                .secrets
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
                sats_opt(record.environment_id.clone()),
                sats_opt(secrets_json),
                record.allow_mac,
                record.gpu_attached,
                record.desired_state.to_sats_json(),
                record.lifecycle.to_sats_json(),
                record.generation,
            ]);
            self.call_reducer("upsert_sandbox", args).await?;
            Ok(record)
        })
    }

    fn update_sandbox_state(
        &self,
        thread_id: &str,
        desired_state: DesiredSandboxState,
        lifecycle: SandboxLifecycle,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let args = json!([
                thread_id,
                desired_state.to_sats_json(),
                lifecycle.to_sats_json()
            ]);
            self.call_reducer("update_sandbox_state", args).await?;
            Ok(())
        })
    }

    fn delete_sandbox(&self, thread_id: &str) -> BoxFuture<'_, Result<bool, StoreError>> {
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            let existed = self.get_sandbox(&thread_id).await?.is_some();
            if existed {
                self.call_reducer("delete_sandbox", json!([thread_id]))
                    .await?;
            }
            Ok(existed)
        })
    }

    fn put_history_chunk(
        &self,
        chunk: HistoryChunk,
        _if_none_match_star: bool,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            let args = json!([
                chunk.chunk_key,
                chunk.store_id,
                chunk.session_id,
                chunk.first_seq,
                chunk.last_seq,
                chunk.gzip_bytes,
            ]);
            self.call_reducer("put_history_chunk", args).await?;
            Ok(())
        })
    }

    fn enqueue_relay(
        &self,
        from_thread_id: &str,
        to_thread_id: &str,
        request_id: &str,
        action: RelayAction,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<Option<u64>, StoreError>> {
        let from_thread_id = from_thread_id.to_owned();
        let to_thread_id = to_thread_id.to_owned();
        let request_id = request_id.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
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
                sql_quote(&request_id)
            );
            let rows = self.sql(&query).await?;
            Ok(rows.iter().filter_map(|r| row_u64(r, "id")).max())
        })
    }

    fn ack_relay(
        &self,
        id: u64,
        delivery: RelayDeliveryState,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.call_reducer("ack_relay", json!([id, delivery.to_sats_json()]))
                .await?;
            Ok(())
        })
    }

    fn upsert_loop(&self, record: LoopRecord) -> BoxFuture<'_, Result<LoopRecord, StoreError>> {
        Box::pin(async move {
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
        })
    }

    fn delete_loop(&self, loop_id: &str) -> BoxFuture<'_, Result<bool, StoreError>> {
        let loop_id = loop_id.to_owned();
        Box::pin(async move {
            let existed = self.get_loop(&loop_id).await?.is_some();
            if existed {
                self.call_reducer("delete_loop", json!([loop_id])).await?;
            }
            Ok(existed)
        })
    }

    fn ack_loop_run(
        &self,
        id: u64,
        next_state: LoopRunState,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.call_reducer("ack_loop_run", json!([id, next_state.to_sats_json()]))
                .await?;
            Ok(())
        })
    }

    fn append_diagnostic(
        &self,
        store_id: &str,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let store_id = store_id.to_owned();
        let kind = kind.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
            self.call_reducer("append_diagnostic", json!([store_id, kind, payload_json]))
                .await?;
            Ok(())
        })
    }

    fn upsert_project(&self, record: ProjectRecord) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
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
        })
    }

    fn upsert_thread_row(&self, record: ThreadRowRecord) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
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
        })
    }

    fn append_thread_event(
        &self,
        thread_id: &str,
        sequence: u64,
        kind: &str,
        payload_json: &str,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        let thread_id = thread_id.to_owned();
        let kind = kind.to_owned();
        let payload_json = payload_json.to_owned();
        Box::pin(async move {
            self.call_reducer(
                "append_thread_event",
                json!([thread_id, sequence, kind, payload_json]),
            )
            .await?;
            Ok(())
        })
    }

    fn upsert_environment(
        &self,
        record: EnvironmentRowRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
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
        })
    }

    fn upsert_queued_message(
        &self,
        record: QueuedMessageRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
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
        })
    }

    fn upsert_interaction(
        &self,
        record: PendingInteractionRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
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
        })
    }

    fn upsert_cloud_command(
        &self,
        record: CloudCommandRecord,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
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
        })
    }
}
