pub mod client;
pub mod driver;
pub mod error;
pub mod types;

pub use client::{
    DEFAULT_SOCKET_CANDIDATES, DetectedBackend, LxcClient, LxcRequestOptions, RequestBody,
    detect_backend,
};
pub use driver::{
    CORE_ENV_PATH, CORE_PORT_INTERNAL, LxcSandboxDriver, PORT_MAX, PORT_MIN, serialize_env_file,
    validate_sandbox_name,
};
pub use error::LxcError;
pub use types::{
    BoxFuture, CreateSandboxOptions, ExecOptions, ExecOutcome, ExecResult, HostHealth,
    LxcBackendKind, SandboxBootstrap, SandboxDriver, SandboxState, SandboxSummary,
};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UnixListener};
    use tokio::sync::Mutex;

    use super::*;
    use crate::client::detect_backend_from;

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        target: String,
        headers: BTreeMap<String, String>,
        body: Vec<u8>,
    }

    #[derive(Debug)]
    struct MockResponse {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
        delay: Option<Duration>,
    }

    impl MockResponse {
        fn json(status: u16, value: Value) -> Self {
            Self {
                status,
                content_type: "application/json",
                body: serde_json::to_vec(&value).expect("serialize mock json"),
                delay: None,
            }
        }

        fn raw(status: u16, bytes: Vec<u8>) -> Self {
            Self {
                status,
                content_type: "application/octet-stream",
                body: bytes,
                delay: None,
            }
        }

        fn delayed_json(status: u16, value: Value, delay: Duration) -> Self {
            let mut r = Self::json(status, value);
            r.delay = Some(delay);
            r
        }
    }

    struct MockServer {
        socket_path: PathBuf,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.handle.abort();
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }

    async fn spawn_mock_server<F>(label: &str, handler: F) -> MockServer
    where
        F: Fn(&RecordedRequest) -> MockResponse + Send + Sync + 'static,
    {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let socket_path = std::env::temp_dir().join(format!(
            "cloudroom-lxc-test-{label}-{}-{nanos}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket_path);

        let listener = UnixListener::bind(&socket_path).expect("bind mock unix socket");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_for_task = Arc::clone(&requests);
        let handler = Arc::new(handler);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let reqs = Arc::clone(&reqs_for_task);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Some(req) = read_http_request(&mut stream).await else {
                        return;
                    };
                    reqs.lock().await.push(req.clone());
                    let resp = handler(&req);
                    if let Some(delay) = resp.delay {
                        tokio::time::sleep(delay).await;
                    }
                    let reason = match resp.status {
                        200 => "OK",
                        202 => "Accepted",
                        400 => "Bad Request",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp.status,
                        resp.content_type,
                        resp.body.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&resp.body).await;
                    let _ = stream.flush().await;
                });
            }
        });

        MockServer {
            socket_path,
            requests,
            handle,
        }
    }

    async fn read_http_request(stream: &mut tokio::net::UnixStream) -> Option<RecordedRequest> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };

        let header_text = String::from_utf8_lossy(&buf[..header_end - 4]);
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_owned();
        let target = parts.next()?.to_owned();

        let mut headers = BTreeMap::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim().to_owned();
                if key == "content-length" {
                    content_length = val.parse::<usize>().unwrap_or(0);
                }
                headers.insert(key, val);
            }
        }

        let mut body = buf[header_end..].to_vec();
        while body.len() < content_length {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_length);

        Some(RecordedRequest {
            method,
            target,
            headers,
            body,
        })
    }

    fn base_create_options(core_port: u16) -> CreateSandboxOptions {
        let mut core_env = BTreeMap::new();
        core_env.insert("PORT".to_owned(), CORE_PORT_INTERNAL.to_string());
        core_env.insert("API_TOKEN".to_owned(), "tok with $special\"chars`".to_owned());

        let mut labels = BTreeMap::new();
        labels.insert("tenant".to_owned(), "acme".to_owned());
        labels.insert("user.cloudroom.port".to_owned(), "9999".to_owned());
        labels.insert("user.cloudroom.sandbox".to_owned(), "false".to_owned());
        labels.insert("security.privileged".to_owned(), "true".to_owned());

        CreateSandboxOptions {
            template: "cloudroom-base".to_owned(),
            core_port,
            callback_port: Some(9860),
            bootstrap: SandboxBootstrap::Thread(core_env),
            profiles: vec!["default".to_owned()],
            memory_limit: Some("4GiB".to_owned()),
            cpu_limit: Some("2".to_owned()),
            pids_limit: None,
            attach_gpu: true,
            storage_pool: Some("nvme".to_owned()),
            labels,
        }
    }

    #[test]
    fn validates_sandbox_names() {
        assert!(validate_sandbox_name("room-a").is_ok());
        assert!(validate_sandbox_name("room-abc-123").is_ok());
        assert!(validate_sandbox_name(&format!("room-{}", "a".repeat(57))).is_ok());

        assert!(validate_sandbox_name("").is_err());
        assert!(validate_sandbox_name("room-").is_err());
        assert!(validate_sandbox_name("other-abc").is_err());
        assert!(validate_sandbox_name("room-ABC").is_err());
        assert!(validate_sandbox_name("room-a_b").is_err());
        assert!(validate_sandbox_name(&format!("room-{}", "a".repeat(58))).is_err());
    }

    #[test]
    fn serializes_and_validates_env_file() {
        let mut env = BTreeMap::new();
        env.insert("SIMPLE".to_owned(), "value_1./:@+=,-".to_owned());
        env.insert("QUOTED".to_owned(), "a b$c\"d`e\\f".to_owned());
        env.insert("EMPTY".to_owned(), String::new());

        let out = serialize_env_file(&env).expect("valid env");
        assert_eq!(
            out,
            "EMPTY=\"\"\nQUOTED=\"a b\\$c\\\"d\\`e\\\\f\"\nSIMPLE=value_1./:@+=,-\n"
        );

        let mut bad_key = BTreeMap::new();
        bad_key.insert("1BAD".to_owned(), "x".to_owned());
        assert!(serialize_env_file(&bad_key).is_err());

        let mut bad_nl = BTreeMap::new();
        bad_nl.insert("OK".to_owned(), "line1\nline2".to_owned());
        assert!(serialize_env_file(&bad_nl).is_err());

        let mut bad_cr = BTreeMap::new();
        bad_cr.insert("OK".to_owned(), "line1\rline2".to_owned());
        assert!(serialize_env_file(&bad_cr).is_err());

        let mut bad_nul = BTreeMap::new();
        bad_nul.insert("OK".to_owned(), "a\0b".to_owned());
        assert!(serialize_env_file(&bad_nul).is_err());
    }

    #[test]
    fn detects_backend_and_env_overrides() {
        let incus = detect_backend_from(
            None,
            None,
            None,
            None,
            DEFAULT_SOCKET_CANDIDATES,
            |p| p == "/var/lib/incus/unix.socket",
        )
        .expect("detect incus");
        assert_eq!(incus.backend, LxcBackendKind::Incus);
        assert_eq!(incus.socket_path, "/var/lib/incus/unix.socket");

        let lxd_snap = detect_backend_from(
            None,
            None,
            None,
            None,
            DEFAULT_SOCKET_CANDIDATES,
            |p| p == "/var/snap/lxd/common/lxd/unix.socket",
        )
        .expect("detect snap lxd");
        assert_eq!(lxd_snap.backend, LxcBackendKind::Lxd);
        assert_eq!(lxd_snap.socket_path, "/var/snap/lxd/common/lxd/unix.socket");

        let overridden = detect_backend_from(
            None,
            None,
            Some("/run/custom/lxd.sock"),
            None,
            DEFAULT_SOCKET_CANDIDATES,
            |_| false,
        )
        .expect("env override socket");
        assert_eq!(overridden.backend, LxcBackendKind::Lxd);
        assert_eq!(overridden.socket_path, "/run/custom/lxd.sock");

        let forced = detect_backend_from(
            None,
            None,
            Some("/run/custom/socket"),
            Some("incus"),
            DEFAULT_SOCKET_CANDIDATES,
            |_| false,
        )
        .expect("env override backend");
        assert_eq!(forced.backend, LxcBackendKind::Incus);

        let bad_backend = detect_backend_from(
            None,
            None,
            None,
            Some("docker"),
            DEFAULT_SOCKET_CANDIDATES,
            |_| true,
        );
        assert!(matches!(bad_backend, Err(LxcError::Config(_))));

        let missing = detect_backend_from(None, None, None, None, DEFAULT_SOCKET_CANDIDATES, |_| {
            false
        });
        assert!(matches!(missing, Err(LxcError::NoSocket { .. })));
    }

    #[tokio::test]
    async fn health_and_list_filter_and_sort_sandboxes() {
        let server = spawn_mock_server("health-list", |req| match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/1.0") => MockResponse::json(
                200,
                json!({
                    "type": "sync",
                    "metadata": {
                        "environment": { "os_name": "Ubuntu", "os_version": "24.04" }
                    }
                }),
            ),
            ("GET", "/1.0/resources") => MockResponse::json(
                200,
                json!({
                    "type": "sync",
                    "metadata": {
                        "cpu": { "total": 16 },
                        "memory": { "used": 4096, "total": 16384 }
                    }
                }),
            ),
            ("GET", "/1.0/storage-pools/default/resources") => MockResponse::json(
                200,
                json!({
                    "type": "sync",
                    "metadata": {
                        "space": { "used": 2000, "total": 10000 }
                    }
                }),
            ),
            ("GET", "/1.0/instances?recursion=1") => MockResponse::json(
                200,
                json!({
                    "type": "sync",
                    "metadata": [
                        {
                            "name": "room-zeta",
                            "status": "Stopped",
                            "config": { "user.cloudroom.sandbox": "true" },
                            "expanded_devices": {
                                "core-api": { "type": "proxy", "listen": "tcp:127.0.0.1:20002" }
                            }
                        },
                        {
                            "name": "non-cloudroom",
                            "status": "Running",
                            "config": {}
                        },
                        {
                            "name": "room-alpha",
                            "status": "Running",
                            "config": {
                                "user.cloudroom.sandbox": "true",
                                "user.cloudroom.port": "20001"
                            },
                            "devices": { "gpu": { "type": "gpu" } }
                        }
                    ]
                }),
            ),
            _ => MockResponse::json(404, json!({ "type": "error", "error": "not found", "error_code": 404 })),
        })
        .await;

        let driver = LxcSandboxDriver::new(server.socket_path.to_string_lossy(), LxcBackendKind::Incus);
        let health = driver.health().await.expect("health");
        assert!(health.ok);
        assert_eq!(health.backend, LxcBackendKind::Incus);
        assert_eq!(health.os, "Ubuntu 24.04");
        assert_eq!(health.cpu_count, 16);
        assert_eq!(health.memory_used_bytes, 4096);
        assert_eq!(health.memory_total_bytes, 16384);
        assert_eq!(health.disk_available_bytes, 8000);
        assert_eq!(health.disk_total_bytes, 10000);
        assert_eq!(health.running, 1);
        assert_eq!(health.sandboxes, 2);

        let all = driver.list(None).await.expect("list all");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "room-alpha");
        assert_eq!(all[0].status, SandboxState::Running);
        assert_eq!(all[0].core_port, Some(20001));
        assert!(all[0].gpu_attached);
        assert_eq!(all[1].name, "room-zeta");
        assert_eq!(all[1].status, SandboxState::Stopped);
        assert_eq!(all[1].core_port, Some(20002));
        assert!(!all[1].gpu_attached);

        let filtered = driver.list(Some("room-z")).await.expect("list filtered");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "room-zeta");
    }

    #[tokio::test]
    async fn create_enforces_mandatory_config_and_pushes_env_then_starts() {
        let server = spawn_mock_server("create-ok", |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/1.0/instances") => MockResponse::json(
                202,
                json!({ "type": "async", "operation": "/1.0/operations/op-create" }),
            ),
            ("GET", t) if t.starts_with("/1.0/operations/op-create/wait") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "id": "op-create", "status_code": 200 } }),
            ),
            ("POST", t) if t.starts_with("/1.0/instances/room-box1/files?path=") => {
                MockResponse::json(200, json!({ "type": "sync" }))
            }
            ("PUT", "/1.0/instances/room-box1/state") => MockResponse::json(
                202,
                json!({ "type": "async", "operation": "/1.0/operations/op-start" }),
            ),
            ("GET", t) if t.starts_with("/1.0/operations/op-start/wait") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "id": "op-start", "status_code": 200 } }),
            ),
            _ => MockResponse::json(404, json!({ "type": "error", "error": "not found", "error_code": 404 })),
        })
        .await;

        let driver = LxcSandboxDriver::new(server.socket_path.to_string_lossy(), LxcBackendKind::Incus);
        let (name, port) = driver
            .create("room-box1", base_create_options(20010))
            .await
            .expect("create");
        assert_eq!(name, "room-box1");
        assert_eq!(port, 20010);

        let recorded = server.requests.lock().await;
        let create_req = recorded
            .iter()
            .find(|r| r.method == "POST" && r.target == "/1.0/instances")
            .expect("create request");
        let body: Value = serde_json::from_slice(&create_req.body).expect("create json");
        let cfg = body["config"].as_object().expect("config object");
        assert_eq!(cfg["security.privileged"], "false");
        assert_eq!(cfg["security.nesting"], "true");
        assert_eq!(cfg["limits.processes"], "8192");
        assert_eq!(cfg["user.cloudroom.sandbox"], "true");
        assert_eq!(cfg["user.cloudroom.port"], "20010");
        assert_eq!(cfg["user.cloudroom.tenant"], "acme");

        let push_req = recorded
            .iter()
            .find(|r| r.method == "POST" && r.target.contains("/files?path="))
            .expect("push env request");
        assert_eq!(push_req.headers.get("x-incus-mode").map(String::as_str), Some("0640"));
        assert_eq!(push_req.headers.get("x-incus-uid").map(String::as_str), Some("0"));
        assert_eq!(push_req.headers.get("x-incus-gid").map(String::as_str), Some("0"));
        assert_eq!(push_req.headers.get("x-incus-type").map(String::as_str), Some("file"));
        assert_eq!(push_req.headers.get("x-incus-write").map(String::as_str), Some("overwrite"));
        let env_text = String::from_utf8(push_req.body.clone()).expect("env utf8");
        assert!(env_text.contains("PORT=9840\n"));
        assert!(env_text.contains("API_TOKEN=\"tok with \\$special\\\"chars\\`\"\n"));
    }

    #[tokio::test]
    async fn create_prevalidates_env_and_rolls_back_on_start_failure() {
        let server = spawn_mock_server("create-rollback", |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/1.0/instances") => MockResponse::json(
                202,
                json!({ "type": "async", "operation": "/1.0/operations/op-c" }),
            ),
            ("GET", t) if t.starts_with("/1.0/operations/op-c/wait") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "id": "op-c", "status_code": 200 } }),
            ),
            ("POST", t) if t.starts_with("/1.0/instances/room-fail/files?path=") => {
                MockResponse::json(200, json!({ "type": "sync" }))
            }
            ("PUT", "/1.0/instances/room-fail/state") => MockResponse::json(
                500,
                json!({ "type": "error", "error": "boom start failed", "error_code": 500 }),
            ),
            ("GET", "/1.0/instances/room-fail") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "name": "room-fail", "status": "Stopped" } }),
            ),
            ("DELETE", "/1.0/instances/room-fail") => MockResponse::json(
                202,
                json!({ "type": "async", "operation": "/1.0/operations/op-d" }),
            ),
            ("GET", t) if t.starts_with("/1.0/operations/op-d/wait") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "id": "op-d", "status_code": 200 } }),
            ),
            _ => MockResponse::json(404, json!({ "type": "error", "error": "not found", "error_code": 404 })),
        })
        .await;

        let driver = LxcSandboxDriver::new(server.socket_path.to_string_lossy(), LxcBackendKind::Incus);

        let mut bad_opts = base_create_options(20020);
        let SandboxBootstrap::Thread(env) = &mut bad_opts.bootstrap else {
            panic!("expected thread bootstrap");
        };
        env.insert("BAD-KEY".to_owned(), "v".to_owned());
        assert!(driver.create("room-fail", bad_opts).await.is_err());
        assert!(server.requests.lock().await.is_empty());

        let err = driver
            .create("room-fail", base_create_options(20021))
            .await
            .expect_err("start should fail");
        assert!(err.to_string().contains("boom start failed"));

        let recorded = server.requests.lock().await;
        assert!(recorded.iter().any(|r| r.method == "DELETE" && r.target == "/1.0/instances/room-fail"));
    }

    #[tokio::test]
    async fn stop_and_delete_are_idempotent_and_use_lxd_headers() {
        let server = spawn_mock_server("stop-del-lxd", |req| match (req.method.as_str(), req.target.as_str()) {
            ("PUT", "/1.0/instances/room-stopped/state") => MockResponse::json(
                400,
                json!({ "type": "error", "error": "The instance is already stopped", "error_code": 400 }),
            ),
            ("GET", "/1.0/instances/room-missing") => MockResponse::json(
                404,
                json!({ "type": "error", "error": "Instance not found", "error_code": 404 }),
            ),
            ("GET", "/1.0/instances/room-run") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "name": "room-run", "status": "Running" } }),
            ),
            ("PUT", "/1.0/instances/room-run/state") => MockResponse::json(
                202,
                json!({ "type": "async", "operation": "/1.0/operations/op-stop" }),
            ),
            ("GET", t) if t.starts_with("/1.0/operations/op-stop/wait") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "id": "op-stop", "status_code": 200 } }),
            ),
            ("DELETE", "/1.0/instances/room-run") => MockResponse::json(
                404,
                json!({ "type": "error", "error": "already gone", "error_code": 404 }),
            ),
            ("POST", t) if t.starts_with("/1.0/instances/room-run/files?path=") => {
                MockResponse::json(200, json!({ "type": "sync" }))
            }
            ("GET", t) if t.starts_with("/1.0/instances/room-run/files?path=") => {
                MockResponse::raw(200, b"\x00hello\xff".to_vec())
            }
            _ => MockResponse::json(404, json!({ "type": "error", "error": "not found", "error_code": 404 })),
        })
        .await;

        let driver = LxcSandboxDriver::new(server.socket_path.to_string_lossy(), LxcBackendKind::Lxd);
        driver.stop("room-stopped", false).await.expect("already stopped ignored");
        driver.delete("room-missing").await.expect("missing delete ignored");
        driver.delete("room-run").await.expect("force-stop then 404 delete ignored");

        driver
            .push_file("room-run", "/tmp/blob.bin", vec![1, 2, 3], Some("0600"), Some(1000), Some(1000))
            .await
            .expect("push raw");
        let pulled = driver.pull_file("room-run", "/tmp/blob.bin").await.expect("pull raw");
        assert_eq!(pulled, b"\x00hello\xff");

        let recorded = server.requests.lock().await;
        let stop_req = recorded
            .iter()
            .find(|r| r.method == "PUT" && r.target == "/1.0/instances/room-run/state")
            .expect("force stop request");
        let stop_body: Value = serde_json::from_slice(&stop_req.body).expect("stop json");
        assert_eq!(stop_body["force"], true);

        let push_req = recorded
            .iter()
            .find(|r| r.method == "POST" && r.target.contains("/files?path="))
            .expect("lxd push request");
        assert_eq!(push_req.headers.get("x-lxd-mode").map(String::as_str), Some("0600"));
        assert_eq!(push_req.headers.get("x-lxd-uid").map(String::as_str), Some("1000"));
        assert_eq!(push_req.headers.get("x-lxd-gid").map(String::as_str), Some("1000"));
        assert_eq!(push_req.headers.get("x-lxd-type").map(String::as_str), Some("file"));
        assert_eq!(push_req.headers.get("x-lxd-write").map(String::as_str), Some("overwrite"));
        assert_eq!(push_req.body, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn exec_reads_and_deletes_logs_and_reports_timeouts() {
        let server = spawn_mock_server("exec", |req| match (req.method.as_str(), req.target.as_str()) {
            ("POST", "/1.0/instances/room-ex/exec") => {
                let body: Value = serde_json::from_slice(&req.body).expect("exec json");
                let op = if body["command"][0] == "slow" { "op-slow" } else { "op-fast" };
                MockResponse::json(
                    202,
                    json!({ "type": "async", "operation": format!("/1.0/operations/{op}") }),
                )
            }
            ("GET", t) if t.starts_with("/1.0/operations/op-fast/wait") => MockResponse::json(
                200,
                json!({
                    "type": "sync",
                    "metadata": {
                        "id": "op-fast",
                        "status_code": 200,
                        "metadata": {
                            "return": 7,
                            "output": {
                                "1": "/1.0/instances/room-ex/logs/exec-output/out.log",
                                "2": "err.log"
                            }
                        }
                    }
                }),
            ),
            ("GET", t) if t.starts_with("/1.0/operations/op-slow/wait") => MockResponse::delayed_json(
                200,
                json!({ "type": "sync", "metadata": { "id": "op-slow", "status_code": 200 } }),
                Duration::from_millis(400),
            ),
            ("GET", "/1.0/instances/room-ex/logs/exec-output/out.log") => {
                MockResponse::raw(200, b"hello stdout".to_vec())
            }
            ("GET", "/1.0/instances/room-ex/logs/exec-output/err.log") => {
                MockResponse::raw(200, b"hello stderr".to_vec())
            }
            ("DELETE", t) if t.starts_with("/1.0/instances/room-ex/logs/exec-output/") => {
                MockResponse::json(200, json!({ "type": "sync" }))
            }
            _ => MockResponse::json(404, json!({ "type": "error", "error": "not found", "error_code": 404 })),
        })
        .await;

        let driver = LxcSandboxDriver::new(server.socket_path.to_string_lossy(), LxcBackendKind::Incus);
        let ok = driver
            .exec("room-ex", vec!["echo".to_owned(), "hi".to_owned()], ExecOptions::default())
            .await
            .expect("exec ok");
        assert!(!ok.timed_out());
        assert_eq!(ok.exit_code(), Some(7));
        assert_eq!(ok.stdout(), "hello stdout");
        assert_eq!(ok.stderr(), "hello stderr");

        let timed = driver
            .exec(
                "room-ex",
                vec!["slow".to_owned()],
                ExecOptions {
                    timeout_ms: Some(60),
                    ..Default::default()
                },
            )
            .await
            .expect("exec timeout result");
        assert_eq!(timed, ExecOutcome::TimedOut);
        assert!(timed.timed_out());
        assert_eq!(timed.exit_code(), None);

        let recorded = server.requests.lock().await;
        assert!(recorded.iter().any(|r| r.method == "DELETE" && r.target.ends_with("/out.log")));
        assert!(recorded.iter().any(|r| r.method == "DELETE" && r.target.ends_with("/err.log")));
    }

    #[tokio::test]
    async fn allocate_port_skips_existing_used_and_bound_ports() {
        let server = spawn_mock_server("alloc-port", |req| match (req.method.as_str(), req.target.as_str()) {
            ("GET", "/1.0/instances?recursion=1") => MockResponse::json(
                200,
                json!({
                    "type": "sync",
                    "metadata": [
                        {
                            "name": "room-one",
                            "status": "Running",
                            "config": {
                                "user.cloudroom.sandbox": "true",
                                "user.cloudroom.port": "20000"
                            }
                        }
                    ]
                }),
            ),
            _ => MockResponse::json(404, json!({ "type": "error", "error": "not found", "error_code": 404 })),
        })
        .await;

        let _occupied = TcpListener::bind(("127.0.0.1", 20_002))
            .await
            .expect("bind test port 20002");

        let driver = LxcSandboxDriver::new(server.socket_path.to_string_lossy(), LxcBackendKind::Incus);
        let port = driver.allocate_port(&[20_001]).await.expect("allocate port");
        assert!(port >= 20_003);
    }

    #[tokio::test]
    async fn graceful_stop_timeout_falls_back_to_force_stop() {
        let server = spawn_mock_server("stop-fallback", |req| match (req.method.as_str(), req.target.as_str()) {
            ("PUT", "/1.0/instances/room-stuck/state") => {
                let body: Value = serde_json::from_slice(&req.body).expect("stop json");
                let op = if body["force"] == true {
                    "/1.0/operations/op-force"
                } else {
                    "/1.0/operations/op-graceful"
                };
                MockResponse::json(202, json!({ "type": "async", "operation": op }))
            }
            ("GET", t) if t.starts_with("/1.0/operations/op-graceful/wait") => MockResponse::json(
                200,
                json!({
                    "type": "sync",
                    "metadata": {
                        "id": "op-graceful",
                        "status_code": 400,
                        "err": "Failed shutting down instance, status is \"Running\": context deadline exceeded"
                    }
                }),
            ),
            ("GET", t) if t.starts_with("/1.0/operations/op-force/wait") => MockResponse::json(
                200,
                json!({ "type": "sync", "metadata": { "id": "op-force", "status_code": 200 } }),
            ),
            _ => MockResponse::json(404, json!({ "type": "error", "error": "not found", "error_code": 404 })),
        })
        .await;

        let driver = LxcSandboxDriver::new(server.socket_path.to_string_lossy(), LxcBackendKind::Lxd);
        driver
            .stop("room-stuck", false)
            .await
            .expect("graceful timeout should fall back to force stop");

        let recorded = server.requests.lock().await;
        let stop_bodies: Vec<Value> = recorded
            .iter()
            .filter(|r| r.method == "PUT" && r.target == "/1.0/instances/room-stuck/state")
            .map(|r| serde_json::from_slice(&r.body).expect("stop json"))
            .collect();
        assert_eq!(stop_bodies.len(), 2);
        assert_eq!(stop_bodies[0]["force"], false);
        assert_eq!(stop_bodies[1]["force"], true);
    }
}
