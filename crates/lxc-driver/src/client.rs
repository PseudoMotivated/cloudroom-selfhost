use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use http::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;

use crate::error::LxcError;
use crate::types::LxcBackendKind;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

pub const DEFAULT_SOCKET_CANDIDATES: &[(LxcBackendKind, &str)] = &[
    (
        LxcBackendKind::Lxd,
        "/var/snap/lxd/common/lxd/unix.socket",
    ),
    (LxcBackendKind::Lxd, "/var/lib/lxd/unix.socket"),
    (LxcBackendKind::Incus, "/var/lib/incus/unix.socket"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedBackend {
    pub backend: LxcBackendKind,
    pub socket_path: String,
}

#[derive(Debug, Deserialize)]
pub struct LxcApiEnvelope<T = serde_json::Value> {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub status_code: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_code: Option<i64>,
    #[serde(default)]
    pub operation: Option<String>,
    #[serde(default)]
    pub metadata: Option<T>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LxcOperation<T = serde_json::Value> {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub status_code: Option<i64>,
    #[serde(default)]
    pub err: Option<String>,
    #[serde(default)]
    pub metadata: Option<T>,
}

#[derive(Debug)]
pub struct LxcRawResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

/// Mutually exclusive HTTP request body (prevents supplying both JSON and raw bytes).
#[derive(Debug, Clone, Default)]
pub enum RequestBody {
    #[default]
    Empty,
    Json(serde_json::Value),
    Raw(Vec<u8>),
}

#[derive(Debug, Clone, Default)]
pub struct LxcRequestOptions {
    pub body: RequestBody,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

/// Percent-encode a string for use in a URL path segment or query value (RFC 3986 unreserved set).
pub(crate) fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn decode_uri_component(input: &str) -> Result<String, LxcError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(LxcError::Api {
                    message: format!("Invalid percent-escape in operation identifier: {input}"),
                    status: 0,
                    error_code: None,
                });
            }
            let hi = hex_value(bytes[i + 1]).ok_or_else(|| LxcError::Api {
                message: format!("Invalid percent-escape in operation identifier: {input}"),
                status: 0,
                error_code: None,
            })?;
            let lo = hex_value(bytes[i + 2]).ok_or_else(|| LxcError::Api {
                message: format!("Invalid percent-escape in operation identifier: {input}"),
                status: 0,
                error_code: None,
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| LxcError::Api {
        message: format!("Invalid UTF-8 in operation identifier: {input}"),
        status: 0,
        error_code: None,
    })
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_backend_kind(raw: &str, source: &str) -> Result<LxcBackendKind, LxcError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "incus" => Ok(LxcBackendKind::Incus),
        "lxd" => Ok(LxcBackendKind::Lxd),
        _ => Err(LxcError::Config(format!(
            "Invalid {source} value \"{raw}\": expected \"incus\" or \"lxd\"."
        ))),
    }
}

fn infer_backend_from_socket(socket_path: &str) -> LxcBackendKind {
    if socket_path.to_ascii_lowercase().contains("incus") {
        LxcBackendKind::Incus
    } else {
        LxcBackendKind::Lxd
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Resolve backend and socket path using explicit arguments, env vars, and filesystem probing.
pub fn detect_backend() -> Result<DetectedBackend, LxcError> {
    let env_socket = std::env::var("CLOUDROOM_LXC_SOCKET").ok();
    let env_backend = std::env::var("CLOUDROOM_LXC_BACKEND").ok();
    detect_backend_from(
        None,
        None,
        env_socket.as_deref(),
        env_backend.as_deref(),
        DEFAULT_SOCKET_CANDIDATES,
        |path| Path::new(path).exists(),
    )
}

pub(crate) fn detect_backend_from<F>(
    explicit_socket: Option<&str>,
    explicit_backend: Option<LxcBackendKind>,
    env_socket: Option<&str>,
    env_backend: Option<&str>,
    candidates: &[(LxcBackendKind, &str)],
    exists: F,
) -> Result<DetectedBackend, LxcError>
where
    F: Fn(&str) -> bool,
{
    let backend_override = match explicit_backend {
        Some(kind) => Some(kind),
        None => match non_empty_trimmed(env_backend) {
            Some(raw) => Some(parse_backend_kind(raw, "CLOUDROOM_LXC_BACKEND")?),
            None => None,
        },
    };

    let socket_override =
        non_empty_trimmed(explicit_socket).or_else(|| non_empty_trimmed(env_socket));

    if let Some(socket) = socket_override {
        return Ok(DetectedBackend {
            backend: backend_override.unwrap_or_else(|| infer_backend_from_socket(socket)),
            socket_path: socket.to_owned(),
        });
    }

    if let Some(kind) = backend_override {
        let mut first: Option<&str> = None;
        for &(cand_kind, cand_path) in candidates {
            if cand_kind != kind {
                continue;
            }
            if first.is_none() {
                first = Some(cand_path);
            }
            if exists(cand_path) {
                return Ok(DetectedBackend {
                    backend: kind,
                    socket_path: cand_path.to_owned(),
                });
            }
        }
        if let Some(fallback) = first {
            return Ok(DetectedBackend {
                backend: kind,
                socket_path: fallback.to_owned(),
            });
        }
        return Err(LxcError::NoSocket {
            checked: candidates
                .iter()
                .map(|(_, p)| *p)
                .collect::<Vec<_>>()
                .join(", "),
        });
    }

    for &(cand_kind, cand_path) in candidates {
        if exists(cand_path) {
            return Ok(DetectedBackend {
                backend: cand_kind,
                socket_path: cand_path.to_owned(),
            });
        }
    }

    Err(LxcError::NoSocket {
        checked: candidates
            .iter()
            .map(|(_, p)| *p)
            .collect::<Vec<_>>()
            .join(", "),
    })
}

fn extract_operation_id(operation_ref: &str) -> Result<String, LxcError> {
    let after_ops = operation_ref
        .find("/operations/")
        .map(|idx| &operation_ref[idx + "/operations/".len()..])
        .unwrap_or(operation_ref);
    let end = after_ops.find(['/', '?', '#']).unwrap_or(after_ops.len());
    let raw = &after_ops[..end];
    let decoded = decode_uri_component(raw)?;
    let id = decoded.trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id == "." || id == ".." {
        return Err(LxcError::Api {
            message: format!("Invalid operation identifier: {operation_ref}"),
            status: 0,
            error_code: None,
        });
    }
    Ok(id.to_owned())
}

fn try_parse_error_message(body: &[u8]) -> (String, Option<i64>) {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ("Empty response body".to_owned(), None);
    }
    if let Ok(envelope) = serde_json::from_str::<LxcApiEnvelope<serde_json::Value>>(trimmed)
        && let Some(err) = envelope.error.filter(|s| !s.is_empty())
    {
        return (err, envelope.error_code);
    }
    (trimmed.chars().take(500).collect(), None)
}

/// Explicit client endpoint state: a misconfigured client cannot accidentally dial a socket.
#[derive(Debug, Clone)]
enum ClientEndpoint {
    Ready {
        backend: LxcBackendKind,
        socket_path: String,
    },
    Misconfigured {
        backend: LxcBackendKind,
        socket_path: String,
        reason: String,
    },
}

/// Low-level HTTP/1.1 client over the Incus/LXD Unix domain socket (`/1.0/...`).
#[derive(Debug, Clone)]
pub struct LxcClient {
    endpoint: ClientEndpoint,
    default_timeout: Duration,
}

impl LxcClient {
    #[must_use]
    pub fn new(socket_path: impl Into<String>, backend: LxcBackendKind) -> Self {
        Self {
            endpoint: ClientEndpoint::Ready {
                backend,
                socket_path: socket_path.into(),
            },
            default_timeout: DEFAULT_TIMEOUT,
        }
    }

    #[must_use]
    pub fn auto() -> Self {
        match detect_backend() {
            Ok(detected) => Self::new(detected.socket_path, detected.backend),
            Err(LxcError::Config(reason)) => Self {
                endpoint: ClientEndpoint::Misconfigured {
                    backend: LxcBackendKind::Incus,
                    socket_path: DEFAULT_SOCKET_CANDIDATES[0].1.to_owned(),
                    reason,
                },
                default_timeout: DEFAULT_TIMEOUT,
            },
            Err(LxcError::NoSocket { .. }) => Self::new(
                DEFAULT_SOCKET_CANDIDATES[0].1,
                DEFAULT_SOCKET_CANDIDATES[0].0,
            ),
            Err(other) => Self {
                endpoint: ClientEndpoint::Misconfigured {
                    backend: LxcBackendKind::Incus,
                    socket_path: DEFAULT_SOCKET_CANDIDATES[0].1.to_owned(),
                    reason: other.to_string(),
                },
                default_timeout: DEFAULT_TIMEOUT,
            },
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    #[must_use]
    pub fn backend(&self) -> LxcBackendKind {
        match &self.endpoint {
            ClientEndpoint::Ready { backend, .. }
            | ClientEndpoint::Misconfigured { backend, .. } => *backend,
        }
    }

    #[must_use]
    pub fn socket_path(&self) -> &str {
        match &self.endpoint {
            ClientEndpoint::Ready { socket_path, .. }
            | ClientEndpoint::Misconfigured { socket_path, .. } => socket_path,
        }
    }

    #[must_use]
    pub fn header_prefix(&self) -> &'static str {
        match self.backend() {
            LxcBackendKind::Incus => "X-Incus",
            LxcBackendKind::Lxd => "X-LXD",
        }
    }

    #[must_use]
    pub fn file_headers(
        &self,
        mode: &str,
        uid: u32,
        gid: u32,
        file_type: &str,
    ) -> BTreeMap<String, String> {
        let prefix = self.header_prefix();
        let mut headers = BTreeMap::new();
        headers.insert(format!("{prefix}-mode"), mode.to_owned());
        headers.insert(format!("{prefix}-uid"), uid.to_string());
        headers.insert(format!("{prefix}-gid"), gid.to_string());
        headers.insert(format!("{prefix}-type"), file_type.to_owned());
        headers.insert(format!("{prefix}-write"), "overwrite".to_owned());
        headers
    }

    pub async fn request(
        &self,
        method: Method,
        path: &str,
        options: LxcRequestOptions,
    ) -> Result<LxcRawResponse, LxcError> {
        let socket_path = match &self.endpoint {
            ClientEndpoint::Ready { socket_path, .. } => socket_path.clone(),
            ClientEndpoint::Misconfigured { reason, .. } => {
                return Err(LxcError::Config(reason.clone()));
            }
        };

        let timeout = options.timeout.unwrap_or(self.default_timeout);
        let method_for_err = method.clone();
        let path_for_err = path.to_owned();

        let (payload, default_content_type): (Vec<u8>, Option<&'static str>) = match options.body {
            RequestBody::Empty => (Vec::new(), None),
            RequestBody::Json(json) => (serde_json::to_vec(&json)?, Some("application/json")),
            RequestBody::Raw(raw) => (raw, Some("application/octet-stream")),
        };

        let mut req_builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, "localhost")
            .header(CONNECTION, "close");

        let has_content_type = options
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"));
        let has_content_length = options
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-length"));

        if let Some(ct) = default_content_type
            && !has_content_type
        {
            req_builder = req_builder.header(CONTENT_TYPE, ct);
        }
        if (!payload.is_empty() || default_content_type.is_some()) && !has_content_length {
            req_builder = req_builder.header(CONTENT_LENGTH, payload.len().to_string());
        }

        for (key, value) in &options.headers {
            let name = HeaderName::from_bytes(key.as_bytes()).map_err(|e| {
                LxcError::InvalidInput(format!("Invalid HTTP header name \"{key}\": {e}"))
            })?;
            let val = HeaderValue::from_str(value).map_err(|e| {
                LxcError::InvalidInput(format!("Invalid HTTP header value for \"{key}\": {e}"))
            })?;
            req_builder = req_builder.header(name, val);
        }

        let req = req_builder.body(Full::new(Bytes::from(payload)))?;

        let fut = async move {
            let stream = UnixStream::connect(&socket_path).await?;
            let io = TokioIo::new(stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;

            tokio::spawn(async move {
                if let Err(err) = conn.await {
                    tracing::debug!(error = %err, "LXC Unix socket HTTP connection closed");
                }
            });

            let res = sender.send_request(req).await?;
            let status = res.status().as_u16();
            let headers = res.headers().clone();
            let body = res.into_body().collect().await?.to_bytes().to_vec();

            Ok::<LxcRawResponse, LxcError>(LxcRawResponse {
                status,
                headers,
                body,
            })
        };

        if timeout.is_zero() {
            fut.await
        } else {
            tokio::time::timeout(timeout, fut).await.map_err(|_| {
                LxcError::Timeout(format!(
                    "{method_for_err} {path_for_err} timed out after {}ms.",
                    timeout.as_millis()
                ))
            })?
        }
    }

    pub async fn json(
        &self,
        method: Method,
        path: &str,
        options: LxcRequestOptions,
    ) -> Result<LxcApiEnvelope<serde_json::Value>, LxcError> {
        let method_str = method.to_string();
        let res = self.request(method, path, options).await?;
        let text = String::from_utf8_lossy(&res.body);

        let envelope: LxcApiEnvelope<serde_json::Value> = match serde_json::from_slice(&res.body) {
            Ok(env) => env,
            Err(_) => {
                let snippet: String = text.chars().take(500).collect();
                if res.status >= 400 {
                    return Err(LxcError::Api {
                        message: format!("{method_str} {path} failed ({}): {snippet}", res.status),
                        status: res.status,
                        error_code: None,
                    });
                }
                return Err(LxcError::Api {
                    message: format!(
                        "{method_str} {path} returned invalid JSON: {snippet}"
                    ),
                    status: res.status,
                    error_code: None,
                });
            }
        };

        if res.status >= 400 || envelope.kind == "error" {
            let msg = envelope
                .error
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| envelope.status.as_deref().filter(|s| !s.is_empty()))
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    let snippet: String = text.chars().take(500).collect();
                    if snippet.is_empty() {
                        format!("HTTP {}", res.status)
                    } else {
                        snippet
                    }
                });
            return Err(LxcError::Api {
                message: format!("{method_str} {path} failed ({}): {msg}", res.status),
                status: res.status,
                error_code: envelope.error_code,
            });
        }

        Ok(envelope)
    }

    pub async fn sync<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        options: LxcRequestOptions,
    ) -> Result<Option<T>, LxcError> {
        let timeout = options.timeout;
        let method_str = method.to_string();
        let envelope = self.json(method, path, options).await?;

        let value = if envelope.kind == "async" {
            let op_ref = envelope
                .operation
                .or_else(|| {
                    envelope
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("id"))
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned)
                })
                .ok_or_else(|| LxcError::Api {
                    message: format!(
                        "{method_str} {path} returned async response without operation reference."
                    ),
                    status: 500,
                    error_code: None,
                })?;
            let op = self.wait_operation(&op_ref, timeout).await?;
            op.metadata
        } else {
            envelope.metadata
        };

        match value {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(v) => Ok(Some(serde_json::from_value(v)?)),
        }
    }

    pub async fn wait_operation(
        &self,
        operation_ref: &str,
        timeout: Option<Duration>,
    ) -> Result<LxcOperation<serde_json::Value>, LxcError> {
        let id = extract_operation_id(operation_ref)?;
        let effective_timeout = timeout.unwrap_or(self.default_timeout);
        let query = if !effective_timeout.is_zero() {
            let secs = effective_timeout.as_millis().div_ceil(1000).max(1);
            format!("?timeout={secs}")
        } else {
            String::new()
        };

        let path = format!("/1.0/operations/{}/wait{query}", encode_uri_component(&id));
        let envelope = self
            .json(
                Method::GET,
                &path,
                LxcRequestOptions {
                    timeout: Some(effective_timeout),
                    ..Default::default()
                },
            )
            .await?;

        let op: LxcOperation<serde_json::Value> = match envelope.metadata {
            Some(v) if !v.is_null() => serde_json::from_value(v)?,
            _ => LxcOperation {
                id: id.clone(),
                class: None,
                description: None,
                status: None,
                status_code: None,
                err: None,
                metadata: None,
            },
        };

        if let Some(code) = op.status_code
            && code != 200
        {
            let detail = op
                .err
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| op.status.as_deref().filter(|s| !s.is_empty()))
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("operation status_code={code}"));
            let http_status = u16::try_from(code).unwrap_or(500);
            return Err(LxcError::Api {
                message: format!("Operation {id} failed: {detail}"),
                status: http_status,
                error_code: Some(code),
            });
        }

        Ok(op)
    }

    pub async fn async_operation<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        options: LxcRequestOptions,
        wait_timeout: Option<Duration>,
    ) -> Result<LxcOperation<T>, LxcError> {
        let fallback_timeout = wait_timeout.or(options.timeout);
        let method_str = method.to_string();
        let envelope = self.json(method, path, options).await?;

        if envelope.kind == "async" {
            let op_ref = envelope
                .operation
                .or_else(|| {
                    envelope
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("id"))
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned)
                })
                .ok_or_else(|| LxcError::Api {
                    message: format!(
                        "{method_str} {path} returned async response without operation reference."
                    ),
                    status: 500,
                    error_code: None,
                })?;

            let op = self.wait_operation(&op_ref, fallback_timeout).await?;
            let metadata = match op.metadata {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(serde_json::from_value(v)?),
            };
            return Ok(LxcOperation {
                id: op.id,
                class: op.class,
                description: op.description,
                status: op.status,
                status_code: op.status_code,
                err: op.err,
                metadata,
            });
        }

        let metadata = match envelope.metadata {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(serde_json::from_value(v)?),
        };
        Ok(LxcOperation {
            id: String::new(),
            class: None,
            description: None,
            status: envelope.status,
            status_code: Some(envelope.status_code.unwrap_or(200)),
            err: None,
            metadata,
        })
    }

    pub fn ensure_raw_ok<'a>(
        &self,
        response: &'a LxcRawResponse,
        what: &str,
    ) -> Result<&'a LxcRawResponse, LxcError> {
        if response.status >= 300 {
            let (message, error_code) = try_parse_error_message(&response.body);
            return Err(LxcError::Api {
                message: format!("{what} failed ({}): {message}", response.status),
                status: response.status,
                error_code,
            });
        }
        Ok(response)
    }
}
