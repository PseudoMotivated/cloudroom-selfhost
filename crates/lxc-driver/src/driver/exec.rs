use std::collections::BTreeMap;
use std::time::Duration;

use http::Method;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::client::{LxcRequestOptions, RequestBody, encode_uri_component};
use crate::error::LxcError;
use crate::types::{ExecOptions, ExecOutcome};

use super::LxcSandboxDriver;
use super::env::{validate_remote_path, validate_sandbox_name};

const EXEC_DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Deserialize)]
struct LxcExecMetadata {
    #[serde(rename = "return", default)]
    return_code: Option<i32>,
    #[serde(default)]
    output: BTreeMap<String, String>,
}

fn resolve_exec_log_path(sandbox_name: &str, raw_path: &str) -> Option<String> {
    if raw_path.contains('\0') || raw_path.contains('\\') {
        return None;
    }
    let encoded_name = encode_uri_component(sandbox_name);
    let base_prefix = format!("/1.0/instances/{encoded_name}/logs/exec-output/");
    let raw_prefix = format!("/1.0/instances/{sandbox_name}/logs/exec-output/");

    let normalized = if raw_path.starts_with('/') {
        raw_path.to_owned()
    } else {
        format!("{base_prefix}{}", encode_uri_component(raw_path))
    };

    let suffix = normalized
        .strip_prefix(&base_prefix)
        .or_else(|| normalized.strip_prefix(&raw_prefix))?;

    if suffix.is_empty()
        || suffix
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }

    Some(normalized)
}

impl LxcSandboxDriver {
    async fn read_and_ignore_missing(&self, log_path: &str) -> Result<String, LxcError> {
        let res = self
            .client
            .request(Method::GET, log_path, LxcRequestOptions::default())
            .await?;
        if res.status == 404 {
            return Ok(String::new());
        }
        self.client
            .ensure_raw_ok(&res, &format!("Read exec output {log_path}"))?;
        Ok(String::from_utf8_lossy(&res.body).into_owned())
    }

    pub async fn exec(
        &self,
        name: &str,
        command: Vec<String>,
        options: ExecOptions,
    ) -> Result<ExecOutcome, LxcError> {
        validate_sandbox_name(name)?;
        if command.is_empty() {
            return Err(LxcError::InvalidInput(
                "exec command must not be empty.".to_owned(),
            ));
        }

        let timeout = Duration::from_millis(options.timeout_ms.unwrap_or(EXEC_DEFAULT_TIMEOUT_MS));
        let mut body = Map::new();
        body.insert("command".to_owned(), json!(command));
        body.insert("record-output".to_owned(), Value::Bool(true));
        body.insert("wait-for-websocket".to_owned(), Value::Bool(false));
        if !options.env.is_empty() {
            body.insert("environment".to_owned(), json!(options.env));
        }
        if let Some(cwd) = options.cwd.filter(|s| !s.is_empty()) {
            body.insert("cwd".to_owned(), Value::String(cwd));
        }
        if let Some(user) = options.user {
            body.insert("user".to_owned(), json!(user));
        }

        let path = format!("/1.0/instances/{}/exec", encode_uri_component(name));
        let op = match self
            .client
            .async_operation::<LxcExecMetadata>(
                Method::POST,
                &path,
                LxcRequestOptions {
                    body: RequestBody::Json(Value::Object(body)),
                    ..Default::default()
                },
                Some(timeout),
            )
            .await
        {
            Ok(op) => op,
            Err(err) if err.is_timeout() => {
                return Ok(ExecOutcome::TimedOut);
            }
            Err(err) => return Err(err),
        };

        let exit_code = op.metadata.as_ref().and_then(|m| m.return_code);
        let stdout_path = op
            .metadata
            .as_ref()
            .and_then(|m| m.output.get("1"))
            .and_then(|raw| resolve_exec_log_path(name, raw));
        let stderr_path = op
            .metadata
            .as_ref()
            .and_then(|m| m.output.get("2"))
            .and_then(|raw| resolve_exec_log_path(name, raw));

        let read_result = async {
            let stdout = match stdout_path.as_deref() {
                Some(p) => self.read_and_ignore_missing(p).await?,
                None => String::new(),
            };
            let stderr = match stderr_path.as_deref() {
                Some(p) => self.read_and_ignore_missing(p).await?,
                None => String::new(),
            };
            Ok::<(String, String), LxcError>((stdout, stderr))
        }
        .await;

        if let Some(p) = stdout_path.as_deref() {
            let _ = self
                .client
                .request(Method::DELETE, p, LxcRequestOptions::default())
                .await;
        }
        if let Some(p) = stderr_path.as_deref() {
            let _ = self
                .client
                .request(Method::DELETE, p, LxcRequestOptions::default())
                .await;
        }

        let (stdout, stderr) = read_result?;
        Ok(ExecOutcome::Exited {
            exit_code,
            stdout,
            stderr,
        })
    }

    pub async fn push_file(
        &self,
        name: &str,
        remote_path: &str,
        content: Vec<u8>,
        mode: Option<&str>,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), LxcError> {
        let mode = mode.unwrap_or("0640");
        let uid = uid.unwrap_or(0);
        let gid = gid.unwrap_or(0);
        validate_sandbox_name(name)?;
        validate_remote_path(remote_path)?;
        let headers = self.client.file_headers(mode, uid, gid, "file");
        let path = format!(
            "/1.0/instances/{}/files?path={}",
            encode_uri_component(name),
            encode_uri_component(remote_path)
        );
        let res = self
            .client
            .request(
                Method::POST,
                &path,
                LxcRequestOptions {
                    body: RequestBody::Raw(content),
                    headers,
                    ..Default::default()
                },
            )
            .await?;
        self.client
            .ensure_raw_ok(&res, &format!("Push file {remote_path}"))?;
        Ok(())
    }

    pub async fn pull_file(&self, name: &str, remote_path: &str) -> Result<Vec<u8>, LxcError> {
        validate_sandbox_name(name)?;
        validate_remote_path(remote_path)?;
        let path = format!(
            "/1.0/instances/{}/files?path={}",
            encode_uri_component(name),
            encode_uri_component(remote_path)
        );
        let res = self
            .client
            .request(Method::GET, &path, LxcRequestOptions::default())
            .await?;
        self.client
            .ensure_raw_ok(&res, &format!("Pull file {remote_path}"))?;
        Ok(res.body)
    }
}
