pub mod auth;
pub mod config;
pub mod core_api;
pub mod desktop;
pub mod outbox;
pub mod reaper;
pub mod spare;
pub mod state_cli;
pub mod stdb_client;
pub mod stdb_sync;

use crate::config::BridgeConfig;
use crate::stdb_client::StateStore;
use axum::extract::{DefaultBodyLimit, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use cloudroom_lxc_driver::SandboxDriver;
use http::StatusCode;
use serde_json::{Map, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct AgyLoginRun {
    pub child: tokio::process::Child,
    pub stdin: Option<tokio::process::ChildStdin>,
    pub home_dir: PathBuf,
    pub started_at: Instant,
}

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<BridgeConfig>,
    pub store: Arc<dyn StateStore>,
    pub driver: Arc<dyn SandboxDriver>,
    pub http: reqwest::Client,
    pub started_at: Instant,
    pub wake_locks: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    pub(crate) spare: Arc<tokio::sync::Mutex<Option<spare::Spare>>>,
    pub(crate) refill_spare: Arc<tokio::sync::Notify>,
    pub agy_logins: Arc<tokio::sync::Mutex<HashMap<String, AgyLoginRun>>>,
    pub relay_timeout: Duration,
    pub core_ready_timeout: Duration,
    pub wake_retry_count: usize,
    pub wake_retry_delay: Duration,
}

impl AppState {
    pub fn new(
        config: BridgeConfig,
        store: Arc<dyn StateStore>,
        driver: Arc<dyn SandboxDriver>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build reqwest client");
        let core_ready_timeout = Duration::from_secs(config.core_ready_timeout_secs);
        Self {
            config: Arc::new(config),
            store,
            driver,
            http,
            started_at: Instant::now(),
            wake_locks: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            spare: Arc::new(tokio::sync::Mutex::new(None)),
            refill_spare: Arc::new(tokio::sync::Notify::new()),
            agy_logins: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            relay_timeout: Duration::from_secs(30),
            core_ready_timeout,
            wake_retry_count: 20,
            wake_retry_delay: Duration::from_millis(300),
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

    match state.driver.health().await {
        Ok(health) => {
            body.insert(
                "lxc".to_owned(),
                json!({
                    "ok": true,
                    "backend": health.backend.as_str(),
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
        Ok(template) => {
            body.insert("activeTemplate".to_owned(), json!(template));
        }
        Err(err) => {
            degraded = true;
            body.insert("templateStateError".to_owned(), json!(err));
        }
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
        .route("/api/stdb/sync/environment", post(stdb_sync::handle_sync_environment))
        .route("/api/stdb/sync/queued-message", post(stdb_sync::handle_sync_queued_message))
        .route("/api/stdb/sync/interaction", post(stdb_sync::handle_sync_interaction))
        .route("/api/stdb/sync/command", post(stdb_sync::handle_sync_command))
        .route("/api/stdb/consolidate/batch", post(stdb_sync::handle_consolidate_batch))
        .route("/api/stdb/snapshot", get(stdb_sync::handle_snapshot))
        .route("/api/stdb/threads/{id}/events", get(stdb_sync::handle_thread_events))
        .merge(file_upload_route)
        .merge(core_route)
        .route("/api/desktop/{*route}", any(desktop::handle_desktop_route))
        .fallback(not_found_handler)
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BootstrapAuthPolicy;
    use crate::core_api::{PARENT_BUSY, PARENT_ON_COMPUTER};
    use crate::stdb_client::{
        MemoryStore, SandboxRecord, SpacetimeStore, now_ms, parse_sats_bytes, parse_sats_opt,
        sats_opt, sql_escape, unix_ms_to_iso8601,
    };
    use axum::extract::Path;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use cloudroom_lxc_driver::{
        BoxFuture, CreateSandboxOptions, ExecOptions, ExecOutcome, ExecResult, HostHealth,
        LxcBackendKind, LxcError, SandboxState, SandboxSummary,
    };
    use cloudroom_selfhost_protocol::{
        DesiredSandboxState, DispatchedLoopRun, LoopMode, LoopRunState, RelayAction,
        RelayDeliveryState, SandboxLifecycle, SandboxPort,
    };
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use serde_json::Value;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::Mutex as StdMutex;
    use tokio::net::TcpListener;

    #[derive(Default)]
    struct MockDriverState {
        statuses: HashMap<String, SandboxState>,
        starts: Vec<String>,
        stops: Vec<(String, bool)>,
        deletes: Vec<String>,
        creates: Vec<(String, u16)>,
        health_err: Option<String>,
    }

    #[derive(Clone, Default)]
    struct MockDriver {
        inner: Arc<StdMutex<MockDriverState>>,
    }

    impl MockDriver {
        fn set_status(&self, name: &str, status: SandboxState) {
            self.inner
                .lock()
                .unwrap()
                .statuses
                .insert(name.to_owned(), status);
        }

        fn starts(&self) -> Vec<String> {
            self.inner.lock().unwrap().starts.clone()
        }
    }

    impl SandboxDriver for MockDriver {
        fn backend(&self) -> LxcBackendKind {
            LxcBackendKind::Incus
        }

        fn socket_path(&self) -> &str {
            "/run/incus/unix.socket"
        }

        fn health(&self) -> BoxFuture<'_, Result<HostHealth, LxcError>> {
            let err = self.inner.lock().unwrap().health_err.clone();
            Box::pin(async move {
                if let Some(msg) = err {
                    return Err(LxcError::Config(msg));
                }
                Ok(HostHealth {
                    ok: true,
                    backend: LxcBackendKind::Incus,
                    socket_path: "/run/incus/unix.socket".to_owned(),
                    os: "linux".to_owned(),
                    cpu_count: 8,
                    cpu_load: 0.25,
                    memory_used_bytes: 1_000_000,
                    memory_total_bytes: 16_000_000,
                    disk_available_bytes: 50_000_000,
                    disk_total_bytes: 100_000_000,
                    running: 1,
                    sandboxes: 1,
                })
            })
        }

        fn list(&self, _prefix: Option<&str>) -> BoxFuture<'_, Result<Vec<SandboxSummary>, LxcError>> {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn status(&self, name: &str) -> BoxFuture<'_, Result<SandboxState, LxcError>> {
            let status = self
                .inner
                .lock()
                .unwrap()
                .statuses
                .get(name)
                .copied()
                .unwrap_or(SandboxState::Missing);
            Box::pin(async move { Ok(status) })
        }

        fn get_core_port(&self, _name: &str) -> BoxFuture<'_, Result<Option<u16>, LxcError>> {
            Box::pin(async move { Ok(None) })
        }

        fn create(
            &self,
            name: &str,
            options: CreateSandboxOptions,
        ) -> BoxFuture<'_, Result<(String, u16), LxcError>> {
            let mut st = self.inner.lock().unwrap();
            st.creates.push((name.to_owned(), options.core_port));
            st.statuses.insert(name.to_owned(), SandboxState::Stopped);
            let name = name.to_owned();
            let port = options.core_port;
            Box::pin(async move { Ok((name, port)) })
        }

        fn start(&self, name: &str) -> BoxFuture<'_, Result<(), LxcError>> {
            let mut st = self.inner.lock().unwrap();
            st.starts.push(name.to_owned());
            st.statuses.insert(name.to_owned(), SandboxState::Running);
            Box::pin(async move { Ok(()) })
        }

        fn stop(&self, name: &str, force: bool) -> BoxFuture<'_, Result<(), LxcError>> {
            let mut st = self.inner.lock().unwrap();
            st.stops.push((name.to_owned(), force));
            st.statuses.insert(name.to_owned(), SandboxState::Stopped);
            Box::pin(async move { Ok(()) })
        }

        fn delete(&self, name: &str) -> BoxFuture<'_, Result<(), LxcError>> {
            let mut st = self.inner.lock().unwrap();
            st.deletes.push(name.to_owned());
            st.statuses.remove(name);
            Box::pin(async move { Ok(()) })
        }

        fn exec(
            &self,
            _name: &str,
            _command: Vec<String>,
            _options: ExecOptions,
        ) -> BoxFuture<'_, Result<ExecResult, LxcError>> {
            Box::pin(async move {
                Ok(ExecOutcome::Exited {
                    exit_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                })
            })
        }

        fn push_file(
            &self,
            _name: &str,
            _remote_path: &str,
            _content: Vec<u8>,
            _mode: Option<&str>,
            _uid: Option<u32>,
            _gid: Option<u32>,
        ) -> BoxFuture<'_, Result<(), LxcError>> {
            Box::pin(async move { Ok(()) })
        }

        fn pull_file(
            &self,
            _name: &str,
            _remote_path: &str,
        ) -> BoxFuture<'_, Result<Vec<u8>, LxcError>> {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn allocate_port(&self, used_ports: &[u16]) -> BoxFuture<'_, Result<u16, LxcError>> {
            let port = (20_000u16..30_000)
                .find(|p| !used_ports.contains(p))
                .ok_or(LxcError::NoFreePort { min: 20_000, max: 29_999 });
            Box::pin(async move { port })
        }
    }

    fn test_config(bootstrap_token: Option<&str>) -> BridgeConfig {
        BridgeConfig {
            listen_host: "127.0.0.1".to_owned(),
            listen_port: 0,
            core_callback_url: "http://10.244.0.1:9860/api/core".to_owned(),
            website_url: "http://127.0.0.1:9860".to_owned(),
            data_dir: PathBuf::from("/tmp/cloudroom-stdb-bridge-test"),
            account_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            account_email: "selfhost@local.invalid".to_owned(),
            desktop_token: "a".repeat(64),
            bootstrap_auth: BootstrapAuthPolicy::from_env(bootstrap_token.map(ToOwned::to_owned)),
            sandbox_template: "cloudroom-sandbox".to_owned(),
            template_state_path: PathBuf::from("/nonexistent/template-state.json"),
            sandbox_profiles: vec!["cloudroom-sandbox".to_owned()],
            sandbox_memory_limit: "8GiB".to_owned(),
            sandbox_cpu_limit: "4".to_owned(),
            sandbox_pids_limit: "8192".to_owned(),
            sandbox_idle_sleep_secs: 1800,
            sandbox_max_running: 0,
            sandbox_reaper_interval_secs: 60,
            core_ready_timeout_secs: 10,
            attach_gpu_by_default: false,
            storage_pool: None,
            spacetimedb_url: "http://127.0.0.1:3000".to_owned(),
            spacetimedb_db: "cloudroom".to_owned(),
            spacetimedb_token: None,
        }
    }

    async fn spawn_router(state: Arc<AppState>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state);
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        format!("http://{addr}")
    }

    fn gzip_jsonl(records: &[Value]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        for rec in records {
            let line = format!("{}\n", rec);
            encoder.write_all(line.as_bytes()).unwrap();
        }
        encoder.finish().unwrap()
    }

    #[test]
    fn sats_json_helpers_and_sql_escape() {
        assert_eq!(sats_opt(Some("abc")), json!({ "some": "abc" }));
        assert_eq!(sats_opt::<&str>(None), json!({ "none": [] }));

        assert_eq!(
            parse_sats_opt(&json!({ "some": 42 })),
            Some(&json!(42))
        );
        assert_eq!(parse_sats_opt(&json!({ "none": [] })), None);
        assert_eq!(parse_sats_opt(&Value::Null), None);

        assert_eq!(parse_sats_bytes(&json!([31, 139, 8])).unwrap(), vec![31, 139, 8]);
        assert_eq!(parse_sats_bytes(&json!("0x1f8b08")).unwrap(), vec![0x1f, 0x8b, 0x08]);
        assert_eq!(sql_escape("it's a 'test'"), "it''s a ''test''");
        assert_eq!(unix_ms_to_iso8601(0), "1970-01-01T00:00:00.000Z");
    }

    #[tokio::test]
    async fn spacetime_store_speaks_sats_json_over_http() {
        let calls: Arc<StdMutex<Vec<(String, String)>>> = Arc::new(StdMutex::new(Vec::new()));
        let calls_ref = calls.clone();

        let mock = Router::new()
            .route(
                "/v1/database/{db}/sql",
                axum::routing::post(move |Path(db): Path<String>, body: String| {
                    let calls = calls_ref.clone();
                    async move {
                        calls.lock().unwrap().push((format!("sql:{db}"), body.clone()));
                        if body.contains("FROM sandbox") {
                            Json(json!([{
                                "schema": {
                                    "elements": [
                                        { "name": { "some": "thread_id" } },
                                        { "name": { "some": "sandbox_name" } },
                                        { "name": { "some": "store_id" } },
                                        { "name": { "some": "core_port" } },
                                        { "name": { "some": "core_url" } },
                                        { "name": { "some": "core_token" } },
                                        { "name": { "some": "parent_thread_id" } },
                                        { "name": { "some": "environment_id" } },
                                        { "name": { "some": "secrets_json" } },
                                        { "name": { "some": "allow_mac" } },
                                        { "name": { "some": "gpu_attached" } },
                                        { "name": { "some": "desired_state" } },
                                        { "name": { "some": "lifecycle" } },
                                        { "name": { "some": "generation" } }
                                    ]
                                },
                                "rows": [[
                                    "thr_1", "cr-thr-1", "st_1", 20001, "http://127.0.0.1:20001", "tok1",
                                    { "none": [] }, { "none": [] }, { "none": [] },
                                    true, false, { "Running": [] }, { "Running": { "some": "cr_1" } }, 1
                                ]]
                            }]))
                            .into_response()
                        } else {
                            Json(json!([{ "schema": { "elements": [] }, "rows": [] }]))
                                .into_response()
                        }
                    }
                }),
            )
            .route(
                "/v1/database/{db}/call/{reducer}",
                axum::routing::post(
                    move |Path((db, reducer)): Path<(String, String)>, body: String| {
                        let calls = calls.clone();
                        async move {
                            calls.lock().unwrap().push((format!("call:{db}:{reducer}"), body.clone()));
                            if reducer == "put_history_chunk" && body.contains("dup") {
                                return (StatusCode::CONFLICT, "chunk_exists: duplicate").into_response();
                            }
                            (StatusCode::OK, "").into_response()
                        }
                    },
                ),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        let store = SpacetimeStore::new(
            format!("http://{addr}"),
            "cloudroom",
            Some("stdb-token".to_owned()),
            reqwest::Client::new(),
        );
        let sbx = store.get_sandbox("thr_1").await.unwrap().unwrap();
        assert_eq!(sbx.thread_id, "thr_1");
        assert_eq!(sbx.session_id(), Some("cr_1"));
        assert_eq!(sbx.parent_thread_id, None);
        assert_eq!(sbx.core_port.get(), 20001);
        assert_eq!(sbx.desired_state, DesiredSandboxState::Running);
        assert_eq!(sbx.lifecycle, SandboxLifecycle::Running(Some("cr_1".to_owned())));

        let err = store
            .put_history_chunk(
                crate::stdb_client::HistoryChunk {
                    chunk_key: "dup".to_owned(),
                    store_id: "st_1".to_owned(),
                    session_id: "cr_1".to_owned(),
                    first_seq: 1,
                    last_seq: 2,
                    gzip_bytes: vec![1, 2, 3],
                },
                true,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, crate::stdb_client::StoreError::ChunkExists(_)));
    }

    #[tokio::test]
    async fn health_and_desktop_auth_and_handoff_bootstrap() {
        let store = Arc::new(MemoryStore::new());
        let driver = Arc::new(MockDriver::default());
        let cfg = test_config(Some("boot-secret"));
        let basic = BASE64_STANDARD.encode(format!("{}:{}", cfg.account_id, cfg.desktop_token));
        let base = spawn_router(Arc::new(AppState::new(cfg, store, driver))).await;
        let client = reqwest::Client::new();

        // Wake gates on Core HTTP readiness; the mock driver allocates 20000 first.
        let stub_core = Router::new().route(
            "/v1/health",
            axum::routing::get(|| async { Json(json!({ "status": "ready" })) }),
        );
        let stub_listener = TcpListener::bind("127.0.0.1:20000").await.unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(stub_listener, stub_core).await;
        });

        // /health
        let health: Value = client
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["ok"], true);
        assert_eq!(health["stdbOk"], true);

        // /loops/templates.json
        let tpl: Value = client
            .get(format!("{base}/loops/templates.json"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tpl, json!([]));

        // handoff requires bootstrap token when configured
        let unauth = client
            .post(format!("{base}/api/desktop/handoff"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let handoff: Value = client
            .post(format!("{base}/api/desktop/handoff"))
            .bearer_auth("boot-secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(handoff["sandboxes"]["token"], "a".repeat(64));

        // desktop route rejects unauthenticated
        let resp = client
            .post(format!("{base}/api/desktop/sandboxes"))
            .json(&json!({ "action": "mode" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // desktop Basic auth works + wake creates sandbox
        let wake: Value = client
            .post(format!("{base}/api/desktop/sandboxes"))
            .header("Authorization", format!("Basic {basic}"))
            .json(&json!({ "action": "wake", "thread": "thr_demo1", "session": "cr_demo1" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(wake["state"], "awake");
        assert_eq!(wake["startup"]["source"], "template");

        // unlimited usage
        let usage: Value = client
            .post(format!("{base}/api/desktop/usage"))
            .header("Authorization", format!("Basic {basic}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(usage["plan"], "self-hosted");
        assert_eq!(usage["credits"], 0);
        assert_eq!(usage["credits_limit"], 999_999);
    }

    #[tokio::test]
    async fn core_history_gzip_dedup_412_and_thread_switch() {
        let store = Arc::new(MemoryStore::new());
        let driver = Arc::new(MockDriver::default());
        let now = now_ms();
        store
            .upsert_sandbox(SandboxRecord {
                thread_id: "thr_h1".to_owned(),
                sandbox_name: "cr-thr-h1".to_owned(),
                store_id: "st_h1".to_owned(),
                core_port: SandboxPort::new(20010).unwrap(),
                core_url: "http://127.0.0.1:20010".to_owned(),
                core_token: "core-tok-1".to_owned(),
                parent_thread_id: None,
                environment_id: None,
                secrets: None,
                allow_mac: true,
                gpu_attached: false,
                desired_state: DesiredSandboxState::Running,
                lifecycle: SandboxLifecycle::Running(Some("cr_s1".to_owned())),
                generation: 1,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();

        let base = spawn_router(Arc::new(AppState::new(test_config(None), store, driver))).await;
        let client = reqwest::Client::new();

        // /api/core/uploads
        let uploads: Value = client
            .post(format!("{base}/api/core/uploads"))
            .bearer_auth("core-tok-1")
            .header("x-cloudroom-store", "st_h1")
            .json(&json!({ "chunks": [{ "session": "cr_s1", "first": 1, "last": 2 }] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let put_url = uploads["uploads"][0]["url"].as_str().unwrap().to_owned();

        // PUT gzip chunk
        let chunk1 = gzip_jsonl(&[
            json!({ "sequence": 1, "kind": "a" }),
            json!({ "sequence": 2, "kind": "b" }),
        ]);
        let res = client
            .put(&put_url)
            .header("If-None-Match", "*")
            .body(chunk1.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // Duplicate PUT with If-None-Match: * returns 412
        let dup = client
            .put(&put_url)
            .header("If-None-Match", "*")
            .body(chunk1)
            .send()
            .await
            .unwrap();
        assert_eq!(dup.status(), StatusCode::PRECONDITION_FAILED);

        // Overlapping chunk tests deduplication
        let chunk2 = gzip_jsonl(&[
            json!({ "sequence": 2, "kind": "b-dup" }),
            json!({ "sequence": 3, "kind": "c" }),
        ]);
        let res2 = client
            .put(format!("{base}/files/st_h1/cr_s1/00000000000000000002-00000000000000000003.jsonl.gz"))
            .header("If-None-Match", "*")
            .body(chunk2)
            .send()
            .await
            .unwrap();
        assert_eq!(res2.status(), StatusCode::OK);

        let page: Value = client
            .get(format!("{base}/api/core/records?session=cr_s1&after=0&limit=10"))
            .bearer_auth("core-tok-1")
            .header("x-cloudroom-store", "st_h1")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page["more"], false);
        assert_eq!(page["records"].as_array().unwrap().len(), 3);
        assert_eq!(page["records"][1]["kind"], "b");

        // /api/core/thread mismatch -> 409, continue -> 200
        let mismatch = client
            .post(format!("{base}/api/core/thread"))
            .bearer_auth("core-tok-1")
            .header("x-cloudroom-store", "st_h1")
            .json(&json!({ "session": "cr_wrong" }))
            .send()
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::CONFLICT);

        let cont = client
            .post(format!("{base}/api/core/thread"))
            .bearer_auth("core-tok-1")
            .header("x-cloudroom-store", "st_h1")
            .json(&json!({ "session": "cr_s1", "continue": { "session": "cr_s2" } }))
            .send()
            .await
            .unwrap();
        assert_eq!(cont.status(), StatusCode::OK);

        // /api/core/push -> 404
        let push = client
            .post(format!("{base}/api/core/push"))
            .bearer_auth("core-tok-1")
            .header("x-cloudroom-store", "st_h1")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(push.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn core_relay_strips_unknown_fields_wakes_stopped_and_returns_410_for_local_parent() {
        type CapturedRelay = Arc<StdMutex<Option<(Value, Option<String>)>>>;
        let received: CapturedRelay = Arc::new(StdMutex::new(None));
        let received_ref = received.clone();

        let fake_core = Router::new().route(
            "/v1/sessions/{id}/relay",
            axum::routing::post(
                move |headers: http::HeaderMap, Json(body): Json<Value>| {
                    let received = received_ref.clone();
                    async move {
                        let sender = headers
                            .get("x-cloudroom-sender")
                            .and_then(|v| v.to_str().ok())
                            .map(ToOwned::to_owned);
                        *received.lock().unwrap() = Some((body, sender));
                        Json(json!({ "state": "accepted" }))
                    }
                },
            ),
        );
        let core_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let core_addr = core_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(core_listener, fake_core).await;
        });

        let store = Arc::new(MemoryStore::new());
        let driver = Arc::new(MockDriver::default());
        let now = now_ms();

        // Target parent sandbox is stopped and should be woken on relay
        driver.set_status("cr-thr-parent", SandboxState::Stopped);
        store
            .upsert_sandbox(SandboxRecord {
                thread_id: "thr_parent".to_owned(),
                sandbox_name: "cr-thr-parent".to_owned(),
                store_id: "st_parent".to_owned(),
                core_port: SandboxPort::new(20019).unwrap(),
                core_url: format!("http://{core_addr}"),
                core_token: "parent-tok".to_owned(),
                parent_thread_id: None,
                environment_id: None,
                secrets: None,
                allow_mac: true,
                gpu_attached: false,
                desired_state: DesiredSandboxState::Stopped,
                lifecycle: SandboxLifecycle::Stopped(Some("cr_parent".to_owned())),
                generation: 1,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();

        // Child sandbox pointing to cloud parent
        store
            .upsert_sandbox(SandboxRecord {
                thread_id: "thr_child".to_owned(),
                sandbox_name: "cr-thr-child".to_owned(),
                store_id: "st_child".to_owned(),
                core_port: SandboxPort::new(20020).unwrap(),
                core_url: "http://127.0.0.1:20020".to_owned(),
                core_token: "child-tok".to_owned(),
                parent_thread_id: Some("thr_parent".to_owned()),
                environment_id: None,
                secrets: None,
                allow_mac: true,
                gpu_attached: false,
                desired_state: DesiredSandboxState::Running,
                lifecycle: SandboxLifecycle::Running(Some("cr_child".to_owned())),
                generation: 1,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();

        // Orphan child whose parent runs on the user's computer
        store
            .upsert_sandbox(SandboxRecord {
                thread_id: "thr_orphan".to_owned(),
                sandbox_name: "cr-thr-orphan".to_owned(),
                store_id: "st_orphan".to_owned(),
                core_port: SandboxPort::new(20021).unwrap(),
                core_url: "http://127.0.0.1:20021".to_owned(),
                core_token: "orphan-tok".to_owned(),
                parent_thread_id: Some("thr_local_mac".to_owned()),
                environment_id: None,
                secrets: None,
                allow_mac: true,
                gpu_attached: false,
                desired_state: DesiredSandboxState::Running,
                lifecycle: SandboxLifecycle::Running(Some("cr_orphan".to_owned())),
                generation: 1,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();

        let base = spawn_router(Arc::new(AppState::new(
            test_config(None),
            store.clone(),
            driver.clone(),
        )))
        .await;
        let client = reqwest::Client::new();

        // Relay tell with extra fields gets stripped to strict `Relayed` schema
        let resp = client
            .post(format!("{base}/api/core/relay"))
            .bearer_auth("child-tok")
            .header("x-cloudroom-store", "st_child")
            .json(&json!({
                "action": "tell",
                "thread": "thr_parent",
                "parent": true,
                "label": false,
                "request_id": "relay_123",
                "text": "hello parent"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(driver.starts(), vec!["cr-thr-parent"]);
        let (body, sender) = received.lock().unwrap().clone().unwrap();
        assert_eq!(
            body,
            json!({ "request_id": "relay_123", "action": "tell", "text": "hello parent" })
        );
        assert_eq!(sender.as_deref(), Some("thr_child"));
        assert_eq!(
            store.relay_messages()[0].delivery,
            RelayDeliveryState::Delivered
        );

        // Local parent missing -> 410 verbatim PARENT_ON_COMPUTER
        let gone = client
            .post(format!("{base}/api/core/relay"))
            .bearer_auth("orphan-tok")
            .header("x-cloudroom-store", "st_orphan")
            .json(&json!({
                "action": "tell",
                "thread": "parent",
                "parent": true,
                "request_id": "relay_456",
                "text": "hi mac"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::GONE);
        let gone_body: Value = gone.json().await.unwrap();
        assert_eq!(gone_body["error"], PARENT_ON_COMPUTER);
        let _ = PARENT_BUSY;
    }

    #[tokio::test]
    async fn stdb_sync_api_mirrors_projects_threads_events_and_snapshot() {
        let store = Arc::new(MemoryStore::new());
        let driver = Arc::new(MockDriver::default());
        let cfg = test_config(None);
        let token = cfg.desktop_token.clone();
        let state = Arc::new(AppState::new(cfg, store.clone(), driver));
        let base = spawn_router(state).await;
        let client = reqwest::Client::new();

        // Unauthorized without token
        let unauth = client
            .get(format!("{base}/api/stdb/snapshot"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Sync project
        let p = client
            .post(format!("{base}/api/stdb/sync/project"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "proj_1",
                "name": "Cloudroom",
                "repoUrl": "https://github.com/davidondrej/cloudroom",
                "defaultBranch": "main"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(p.status(), StatusCode::OK);

        // Sync thread
        let t = client
            .post(format!("{base}/api/stdb/sync/thread"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "thr_1",
                "projectId": "proj_1",
                "title": "Build STDB",
                "status": "active"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(t.status(), StatusCode::OK);

        // Sync event batch + duplicate sequence idempotency
        let e = client
            .post(format!("{base}/api/stdb/sync/event"))
            .bearer_auth(&token)
            .json(&json!({
                "events": [
                    { "threadId": "thr_1", "sequence": 1, "kind": "user_message", "payload": { "text": "hi" } },
                    { "threadId": "thr_1", "sequence": 2, "kind": "assistant_message", "payload": { "text": "hello" } },
                    { "threadId": "thr_1", "sequence": 1, "kind": "user_message", "payload": { "text": "dup" } }
                ]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(e.status(), StatusCode::OK);

        // Verify snapshot + events deduplication
        let snap: Value = client
            .get(format!("{base}/api/stdb/snapshot"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snap["counts"]["projects"], 1);
        assert_eq!(snap["counts"]["threads"], 1);

        let evs: Value = client
            .get(format!("{base}/api/stdb/threads/thr_1/events"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(evs["events"].as_array().unwrap().len(), 2);
        assert_eq!(evs["events"][0]["sequence"], 1);
        assert_eq!(evs["events"][1]["sequence"], 2);
    }

    #[tokio::test]
    async fn outbox_wakes_stopped_sandbox_dispatches_prompt_and_skips_paused_loop() {
        let received = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let rec_clone = received.clone();
        let target_app = Router::new().route(
            "/v1/sessions/{id}/relay",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let rec = rec_clone.clone();
                async move {
                    rec.lock().unwrap().push(body);
                    (StatusCode::OK, axum::Json(json!({ "ok": true })))
                }
            }),
        );
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(target_listener, target_app).await;
        });
        let target_base = format!("http://{target_addr}");

        let store = Arc::new(MemoryStore::new());
        let driver = Arc::new(MockDriver::default());
        let now = now_ms();

        store
            .upsert_sandbox(SandboxRecord {
                thread_id: "thr_loop".to_owned(),
                sandbox_name: "room-thr-loop".to_owned(),
                store_id: "st_loop".to_owned(),
                core_port: SandboxPort::new(20_020).unwrap(),
                core_url: target_base,
                core_token: "loop-core-tok".to_owned(),
                parent_thread_id: None,
                environment_id: None,
                secrets: None,
                allow_mac: true,
                gpu_attached: false,
                desired_state: DesiredSandboxState::Stopped,
                lifecycle: SandboxLifecycle::Stopped(Some("cr_loop_sess".to_owned())),
                generation: 1,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();
        driver.set_status("room-thr-loop", SandboxState::Stopped);

        store
            .upsert_loop(crate::stdb_client::LoopRecord {
                id: "loop_active".to_owned(),
                project_id: "proj_1".to_owned(),
                name: "Health Check".to_owned(),
                schedule: json!({ "every": "15m" }).as_object().unwrap().clone(),
                payload: json!({ "thread_id": "thr_loop", "prompt": "check health" })
                    .as_object()
                    .unwrap()
                    .clone(),
                mode: LoopMode::Active(900),
                last_run_at_ms: None,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();
        store
            .upsert_loop(crate::stdb_client::LoopRecord {
                id: "loop_paused".to_owned(),
                project_id: "proj_1".to_owned(),
                name: "Paused Loop".to_owned(),
                schedule: json!({ "every": "15m" }).as_object().unwrap().clone(),
                payload: json!({ "thread_id": "thr_loop", "prompt": "should not run" })
                    .as_object()
                    .unwrap()
                    .clone(),
                mode: LoopMode::Paused(900),
                last_run_at_ms: None,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();

        let id1 = store.push_outbox("loop_active", "{}");
        let id2 = store.push_outbox("loop_paused", "{}");

        let state = Arc::new(AppState::new(test_config(None), store.clone(), driver.clone()));
        let count = crate::outbox::process_outbox_once(&state).await;
        assert_eq!(count, 2);
        assert_eq!(driver.starts(), vec!["room-thr-loop"]);

        let sent = received.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["action"], "tell");
        assert_eq!(sent[0]["text"], "check health");

        let items = store.outbox_items();
        assert_eq!(
            items.iter().find(|i| i.id == id1).unwrap().state,
            LoopRunState::Dispatched(DispatchedLoopRun {
                request_id: format!("loop_{id1}"),
                woke_sandbox: true,
            })
        );
        assert_eq!(
            items.iter().find(|i| i.id == id2).unwrap().state,
            LoopRunState::Skipped("loop_paused".to_owned())
        );
    }

    #[tokio::test]
    async fn explicit_state_machines_reject_illegal_transitions() {
        let store = Arc::new(MemoryStore::new());
        let now = now_ms();

        // 1. SandboxLifecycle: Missing -> Stopped is forbidden
        store
            .upsert_sandbox(SandboxRecord {
                thread_id: "thr_sm".to_owned(),
                sandbox_name: "cr-thr-sm".to_owned(),
                store_id: "st_sm".to_owned(),
                core_port: SandboxPort::new(20_050).unwrap(),
                core_url: "http://127.0.0.1:20050".to_owned(),
                core_token: "tok".to_owned(),
                parent_thread_id: None,
                environment_id: None,
                secrets: None,
                allow_mac: true,
                gpu_attached: false,
                desired_state: DesiredSandboxState::Stopped,
                lifecycle: SandboxLifecycle::Missing,
                generation: 1,
                created_at_ms: now,
                updated_at_ms: now,
            })
            .await
            .unwrap();
        assert!(
            store
                .update_sandbox_state(
                    "thr_sm",
                    DesiredSandboxState::Stopped,
                    SandboxLifecycle::Stopped(None),
                )
                .await
                .is_err()
        );

        // 2. RelayDeliveryState: terminal Delivered cannot transition again; empty Failed rejected
        let rid = store
            .enqueue_relay("thr_a", "thr_b", "req_1", RelayAction::Tell, "{}")
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .ack_relay(rid, RelayDeliveryState::Failed("   ".to_owned()))
                .await
                .is_err()
        );
        store
            .ack_relay(rid, RelayDeliveryState::Delivered)
            .await
            .unwrap();
        assert!(
            store
                .ack_relay(rid, RelayDeliveryState::Failed("late".to_owned()))
                .await
                .is_err()
        );

        // 3. LoopMode: Active(0) rejected
        assert!(
            store
                .upsert_loop(crate::stdb_client::LoopRecord {
                    id: "loop_bad".to_owned(),
                    project_id: "proj_1".to_owned(),
                    name: "Bad".to_owned(),
                    schedule: Map::new(),
                    payload: Map::new(),
                    mode: LoopMode::Active(0),
                    created_at_ms: now,
                    updated_at_ms: now,
                    last_run_at_ms: None,
                })
                .await
                .is_err()
        );

        // 4. LoopRunState: Pending -> Done forbidden (must go through Dispatched); Skipped is terminal
        let oid = store.push_outbox("loop_1", "{}");
        assert!(
            store
                .ack_loop_run(oid, LoopRunState::Done("{}".to_owned()))
                .await
                .is_err()
        );
        store
            .ack_loop_run(oid, LoopRunState::Skipped("paused".to_owned()))
            .await
            .unwrap();
        assert!(
            store
                .ack_loop_run(oid, LoopRunState::Failed("late".to_owned()))
                .await
                .is_err()
        );

        // 5. ThreadLifecycleState via HTTP: invalid status -> 400, Deleted -> Active -> 409
        let driver = Arc::new(MockDriver::default());
        let cfg = test_config(None);
        let token = cfg.desktop_token.clone();
        let base = spawn_router(Arc::new(AppState::new(cfg, store, driver))).await;
        let client = reqwest::Client::new();

        let bad_status = client
            .post(format!("{base}/api/stdb/sync/thread"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "thr_bad",
                "projectId": "proj_1",
                "status": "banana"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_status.status(), StatusCode::BAD_REQUEST);

        let del = client
            .post(format!("{base}/api/stdb/sync/thread"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "thr_del",
                "projectId": "proj_1",
                "status": "deleted"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), StatusCode::OK);

        let resurrect = client
            .post(format!("{base}/api/stdb/sync/thread"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "thr_del",
                "projectId": "proj_1",
                "status": "active"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resurrect.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn consolidate_batch_ingests_phase2a_domain_and_enforces_state_machines() {
        let store = Arc::new(MemoryStore::new());
        let driver = Arc::new(MockDriver::default());
        let cfg = test_config(None);
        let token = cfg.desktop_token.clone();
        let base = spawn_router(Arc::new(AppState::new(cfg, store, driver))).await;
        let client = reqwest::Client::new();

        // Batch consolidate projects + environments + threads + events + queued + interactions + commands
        let resp: Value = client
            .post(format!("{base}/api/stdb/consolidate/batch"))
            .bearer_auth(&token)
            .json(&json!({
                "projects": [
                    { "id": "proj_1", "name": "Cloudroom", "defaultBranch": "main" }
                ],
                "environments": [
                    { "id": "env_1", "projectId": "proj_1", "hostId": "host_1", "path": "/work/cr", "status": "ready", "isWorktree": true }
                ],
                "threads": [
                    { "id": "thr_1", "projectId": "proj_1", "title": "Consolidate", "status": "active" }
                ],
                "events": [
                    { "threadId": "thr_1", "sequence": 1, "kind": "user_message", "payload": { "text": "go" } }
                ],
                "queuedMessages": [
                    { "id": "qm_1", "threadId": "thr_1", "content": "next", "sortKey": "0001", "state": "waiting" }
                ],
                "interactions": [
                    { "id": "int_1", "threadId": "thr_1", "originKind": "provider", "status": "pending", "payload": { "q": "ship?" } }
                ],
                "commands": [
                    { "id": "cmd_1", "threadId": "thr_1", "command": "prompt", "state": "sending", "input": { "text": "hi" } }
                ]
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();

        assert_eq!(resp["ok"], true);
        assert_eq!(resp["consolidationPhase"], "2A");
        assert_eq!(resp["synced"]["environments"], 1);
        assert_eq!(resp["synced"]["queuedMessages"], 1);
        assert_eq!(resp["synced"]["interactions"], 1);
        assert_eq!(resp["synced"]["commands"], 1);
        assert_eq!(resp["warnings"].as_array().unwrap().len(), 0);

        // Verify snapshot exposes all consolidated counts
        let snap: Value = client
            .get(format!("{base}/api/stdb/snapshot"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snap["counts"]["environments"], 1);
        assert_eq!(snap["counts"]["queuedMessages"], 1);
        assert_eq!(snap["counts"]["pendingInteractions"], 1);
        assert_eq!(snap["counts"]["cloudCommands"], 1);

        // Illegal transition on queued_message: Waiting -> Dispatched (must claim first) -> 409
        let bad_qm = client
            .post(format!("{base}/api/stdb/sync/queued-message"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "qm_1",
                "threadId": "thr_1",
                "content": "next",
                "sortKey": "0001",
                "state": "dispatched"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_qm.status(), StatusCode::CONFLICT);

        // Resolve interaction then reject double resolution -> 409
        let ok_res = client
            .post(format!("{base}/api/stdb/sync/interaction"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "int_1",
                "threadId": "thr_1",
                "status": "resolved",
                "resolution": "{\"approved\":true}"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(ok_res.status(), StatusCode::OK);

        let double_res = client
            .post(format!("{base}/api/stdb/sync/interaction"))
            .bearer_auth(&token)
            .json(&json!({
                "id": "int_1",
                "threadId": "thr_1",
                "status": "expired"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(double_res.status(), StatusCode::CONFLICT);
    }
}
