pub(crate) mod activation;
pub mod auth;
pub mod config;
pub mod core_api;
pub mod credentials;
pub mod desktop;
pub mod history_codec;
pub mod http_util;
pub mod machine_gate;
pub mod outbox;
pub mod reaper;
pub mod spare;
pub mod stdb_client;
pub mod stdb_sync;

use crate::config::BridgeConfig;
use crate::credentials::AgyLoginRun;
use crate::stdb_client::SpacetimeStore;
use axum::extract::{DefaultBodyLimit, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use cloudroom_host_state::now_ms;
use cloudroom_lxc_driver::LxcSandboxDriver;
use http::StatusCode;
use serde_json::{Map, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub struct RuntimeTimings {
    pub relay_timeout: Duration,
    pub core_ready_timeout: Duration,
    pub wake_retry_count: usize,
    pub wake_retry_delay: Duration,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<BridgeConfig>,
    pub store: Arc<SpacetimeStore>,
    pub driver: Arc<LxcSandboxDriver>,
    pub http: reqwest::Client,
    pub started_at: Instant,
    pub wake_locks: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pub(crate) proof_client: Arc<machine_gate::CallerProofClient>,
    pub(crate) machine_activity: Arc<tokio::sync::Mutex<HashMap<String, i64>>>,
    pub(crate) spare: Arc<tokio::sync::Mutex<Option<spare::Spare>>>,
    pub(crate) refill_spare: Arc<tokio::sync::Notify>,
    pub(crate) agy_logins: Arc<tokio::sync::Mutex<HashMap<String, AgyLoginRun>>>,
    pub(crate) authority: Arc<tokio::sync::Mutex<()>>,
    pub timings: RuntimeTimings,
}

impl AppState {
    pub fn new(
        config: BridgeConfig,
        store: Arc<SpacetimeStore>,
        driver: Arc<LxcSandboxDriver>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build reqwest client");
        let proof_client = Arc::new(machine_gate::CallerProofClient::new(
            config.gui_url.clone(),
            &config.gui_data_dir,
            http.clone(),
        ));
        let core_ready_timeout = Duration::from_secs(config.core_ready_timeout_secs);
        Self {
            config: Arc::new(config),
            store,
            driver,
            http,
            started_at: Instant::now(),
            wake_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            proof_client,
            machine_activity: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            spare: Arc::new(tokio::sync::Mutex::new(None)),
            refill_spare: Arc::new(tokio::sync::Notify::new()),
            agy_logins: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            authority: Arc::new(tokio::sync::Mutex::new(())),
            timings: RuntimeTimings {
                relay_timeout: Duration::from_secs(30),
                core_ready_timeout,
                wake_retry_count: 20,
                wake_retry_delay: Duration::from_millis(300),
            },
        }
    }

    pub(crate) async fn touch_machine_activity(&self, key_or_host: &str) {
        let now = now_ms();
        let mut map = self.machine_activity.lock().await;
        map.insert(key_or_host.to_owned(), now);
    }

    pub(crate) async fn last_machine_activity(
        &self,
        launch_key: &str,
        host_id: Option<&str>,
    ) -> Option<i64> {
        let map = self.machine_activity.lock().await;
        let by_key = map.get(launch_key).copied();
        let by_host = host_id.and_then(|id| map.get(id).copied());
        match (by_key, by_host) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    pub(crate) async fn forget_machine_activity(&self, launch_key: &str, host_id: Option<&str>) {
        let mut map = self.machine_activity.lock().await;
        map.remove(launch_key);
        if let Some(id) = host_id {
            map.remove(id);
        }
    }
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Response {
    let uptime_sec = state.started_at.elapsed().as_secs();
    let mut body = Map::new();
    body.insert("ok".to_owned(), json!(true));
    body.insert("uptimeSec".to_owned(), json!(uptime_sec));

    let mut degraded = false;
    match state.store.list_sandboxes().await {
        Ok(list) => {
            body.insert("sandboxes".to_owned(), json!(list.len()));
            body.insert("stdbOk".to_owned(), json!(true));
        }
        Err(err) => {
            degraded = true;
            body.insert("sandboxes".to_owned(), json!(0));
            body.insert("stdbOk".to_owned(), json!(false));
            body.insert("stdbError".to_owned(), json!(err.to_string()));
        }
    }

    match state
        .driver
        .health(state.config.storage_pool.as_deref())
        .await
    {
        Ok(health) => {
            body.insert(
                "lxc".to_owned(),
                json!({
                    "ok": true,
                    "backend": health.backend,
                    "socketPath": health.socket_path,
                    "os": health.os,
                    "cpuCount": health.cpu_count,
                    "cpuLoad": health.cpu_load,
                    "memoryUsedBytes": health.memory_used_bytes,
                    "memoryTotalBytes": health.memory_total_bytes,
                    "diskAvailableBytes": health.disk_available_bytes,
                    "diskTotalBytes": health.disk_total_bytes,
                    "running": health.running,
                    "sandboxes": health.sandboxes
                }),
            );
        }
        Err(err) => {
            degraded = true;
            body.insert("lxcError".to_owned(), json!(err.to_string()));
        }
    }

    match state.config.resolve_active_sandbox_template() {
        Ok(active_template) => {
            body.insert("activeTemplate".to_owned(), json!(active_template));
        }
        Err(err) => {
            degraded = true;
            body.insert("templateStateError".to_owned(), json!(err));
        }
    }

    if state.config.machine_gate_port != 0 {
        body.insert(
            "machineGatePort".to_owned(),
            json!(state.config.machine_gate_port),
        );
    }

    if degraded {
        body.insert("degraded".to_owned(), json!(true));
    }

    (StatusCode::OK, Json(serde_json::Value::Object(body))).into_response()
}

async fn not_found_handler() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "Not found." }))).into_response()
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let file_upload_route = Router::new()
        .route(
            "/files/{store}/{session}/{file}",
            any(core_api::handle_file_upload),
        )
        .layer(DefaultBodyLimit::disable());

    let core_route = Router::new()
        .route("/api/core/{op}", any(core_api::handle_core_op))
        .layer(DefaultBodyLimit::disable());

    Router::new()
        .route("/health", get(health_handler).head(health_handler))
        .route("/healthz", get(health_handler).head(health_handler))
        .route("/loops/templates.json", get(desktop::loop_templates))
        .route("/api/stdb/sync/project", post(stdb_sync::handle_sync_project))
        .route("/api/stdb/sync/thread", post(stdb_sync::handle_sync_thread))
        .route("/api/stdb/sync/event", post(stdb_sync::handle_sync_event))
        .route(
            "/api/stdb/sync/environment",
            post(stdb_sync::handle_sync_environment),
        )
        .route(
            "/api/stdb/sync/queued-message",
            post(stdb_sync::handle_sync_queued_message),
        )
        .route(
            "/api/stdb/sync/interaction",
            post(stdb_sync::handle_sync_interaction),
        )
        .route("/api/stdb/sync/command", post(stdb_sync::handle_sync_command))
        .route(
            "/api/stdb/consolidate/batch",
            post(stdb_sync::handle_consolidate_batch),
        )
        .route("/api/stdb/snapshot", get(stdb_sync::handle_snapshot))
        .route(
            "/api/stdb/threads/{id}/events",
            get(stdb_sync::handle_thread_events),
        )
        .merge(file_upload_route)
        .merge(core_route)
        .route("/api/desktop/{*route}", any(desktop::handle_desktop_route))
        .fallback(not_found_handler)
        .with_state(state)
}
