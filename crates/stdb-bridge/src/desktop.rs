use crate::{AgyLoginRun, AppState};
use crate::auth::{authenticate_desktop, verify_bootstrap_auth};
use crate::config::{BridgeConfig, random_hex_32};
use crate::stdb_client::{LoopRecord, SandboxRecord, StateStore, StoreError, now_ms, unix_ms_to_iso8601};
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use cloudroom_lxc_driver::{CORE_ENV_PATH, ExecOptions, SandboxBootstrap, SandboxState, serialize_env_file};
use cloudroom_selfhost_protocol::{
    AutoDeletePolicy, DesiredSandboxState, LoopKind, LoopMode, LoopOrigin, LxcObservedState,
    SandboxLifecycle, SandboxPort, SandboxWakePlan, ThreadAccessLevel, resolve_wake_plan,
};
use http::{HeaderMap, Method, StatusCode};
use ring::digest::{SHA256, digest};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;

const MAX_DESKTOP_BODY_BYTES: usize = 2 * 1024 * 1024;

const LOGIN_NAMES: &[&str] = &[
    "claude",
    "codex",
    "pi",
    "github",
    "cursor",
    "opencode",
    "mcp",
    "hermes",
    "devin",
    "kimi",
    "antigravity",
    "openclaw",
    "agent-zero",
    "omp",
    "a0lite",
];

const SAAS_STUB_PATHS: &[&str] = &[
    "popups",
    "leaderboard",
    "referrals",
    "wrapped",
    "gpu",
    "gpu-offer",
    "loop-offer",
    "setup-events",
    "shares",
    "org",
    "push",
    "snippets",
    "plugins",
    "projects",
    "project-shares",
    "connectors",
    "decide",
    "director",
    "inference",
    "uncensored",
    "sandbox-resize",
    "setup-share",
    "project-suggest",
    "refusal-check",
    "search-rank",
    "skill-rank",
    "usage-request",
    "voice-token",
    "config",
];

fn json_response(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(http::header::CACHE_CONTROL, "no-store")],
        Json(body),
    )
        .into_response()
}

pub async fn loop_templates() -> Response {
    json_response(StatusCode::OK, json!([]))
}

pub fn sandbox_name_for_thread(thread_id: &str) -> String {
    let mut slug = String::with_capacity(thread_id.len());
    let mut prev_dash = false;
    for ch in thread_id.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let candidate = if slug.is_empty() {
        "room-sandbox".to_owned()
    } else {
        format!("room-{slug}")
    };
    if candidate.len() <= 62 {
        return candidate;
    }
    let hash = hex::encode(digest(&SHA256, thread_id.as_bytes()).as_ref());
    let prefix = candidate[..53].trim_end_matches('-');
    format!("{prefix}-{}", &hash[..8])
}

fn make_store_id(thread_id: &str) -> String {
    let hash = hex::encode(digest(&SHA256, thread_id.as_bytes()).as_ref());
    format!("st_{}", &hash[..16])
}

fn is_valid_session_id(candidate: &str) -> bool {
    let Some(rest) = candidate.strip_prefix("cr_") else {
        return false;
    };
    !rest.is_empty()
        && rest.len() <= 80
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn normalize_session_id(candidate: Option<&str>, fallback_store_id: &str) -> String {
    if let Some(s) = candidate
        && is_valid_session_id(s)
    {
        return s.to_owned();
    }
    let cleaned: String = fallback_store_id
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                b as char
            } else {
                '_'
            }
        })
        .take(77)
        .collect();
    format!("cr_{cleaned}")
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_secrets_field(value: Option<&Value>) -> Option<Vec<String>> {
    match value {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
        ),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Some(Vec::new());
            }
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed) {
                return Some(
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect(),
                );
            }
            Some(
                trimmed
                    .split(',')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(ToOwned::to_owned)
                    .collect(),
            )
        }
        Some(_) => None,
    }
}

fn hint_for_value(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 8 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("…{tail}")
    } else {
        "set".to_owned()
    }
}

pub fn unlimited_usage_response() -> Value {
    json!({
        "plan": "self-hosted",
        "credits": 0,
        "credits_limit": 999_999,
        "resets_at": null,
        "extra_credits": 0,
        "extra_credits_total": 0,
        "call_eligible": true,
        "threads_left": 999_999,
        "threads_hour_left": 999_999,
        "recheck_seconds": 600,
        "burning": []
    })
}

fn build_handoff_response(config: &BridgeConfig) -> Value {
    json!({
        "account": {
            "id": config.account_id,
            "email": config.account_email
        },
        "sandboxes": {
            "token": config.desktop_token
        }
    })
}

fn build_reach(rec: &SandboxRecord) -> Value {
    let restricted_env = rec
        .environment_id
        .as_deref()
        .is_some_and(|s| !s.is_empty());
    let allow_mac = if restricted_env { false } else { rec.allow_mac };
    json!({
        "keys": rec.secrets,
        "environment": rec.environment_id,
        "allow_mac": allow_mac,
        "mac_jobs": allow_mac,
        "unlockable": rec.secrets.is_some() || !rec.allow_mac
    })
}

#[derive(Debug, Clone, Copy)]
enum WakeSource {
    Template,
    Spare,
    Resume,
    Reuse,
}

impl WakeSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Template => "template",
            Self::Spare => "spare",
            Self::Resume => "resume",
            Self::Reuse => "reuse",
        }
    }
}

/// API view states for `/api/desktop/sandboxes`.
/// Only `Awake` carries a live `SandboxRecord` and optional startup timing.
enum SandboxViewState<'a> {
    New,
    Awake {
        record: &'a SandboxRecord,
        startup: Option<(WakeSource, u64)>,
    },
    Asleep(Option<&'a SandboxRecord>),
    Failed { generation: u64, issue: &'static str },
    Archived,
    Deleted,
}

fn build_view(thread: &str, view: SandboxViewState<'_>) -> Value {
    let (state_str, generation, awake_record, startup, issue) = match view {
        SandboxViewState::New => ("new", 1, None, None, None),
        SandboxViewState::Awake { record, startup } => {
            ("awake", record.generation, Some(record), startup, None)
        }
        SandboxViewState::Asleep(rec) => ("asleep", rec.map(|r| r.generation).unwrap_or(1), None, None, None),
        SandboxViewState::Failed { generation, issue } => ("failed", generation, None, None, Some(issue)),
        SandboxViewState::Archived => ("archived", 1, None, None, None),
        SandboxViewState::Deleted => ("deleted", 1, None, None, None),
    };

    let mut obj = Map::new();
    obj.insert("thread".to_owned(), json!(thread));
    obj.insert("state".to_owned(), json!(state_str));
    obj.insert("generation".to_owned(), json!(generation));
    obj.insert("issue".to_owned(), json!(issue));
    obj.insert("vps".to_owned(), json!(false));
    if let Some(r) = awake_record {
        obj.insert("origin".to_owned(), json!(r.core_url));
        obj.insert("coreUrl".to_owned(), json!(r.core_url));
        obj.insert("token".to_owned(), json!(r.core_token));
        obj.insert("reach".to_owned(), build_reach(r));
    }
    if let Some((source, duration_ms)) = startup {
        obj.insert(
            "startup".to_owned(),
            json!({ "source": source.as_str(), "duration_ms": duration_ms }),
        );
    }
    Value::Object(obj)
}

async fn get_settings(store: &dyn StateStore) -> Result<Map<String, Value>, StoreError> {
    let raw = store.get_config("settings").await?;
    let Some(raw) = raw else {
        return Ok(Map::new());
    };
    Ok(serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default())
}

async fn patch_settings(
    store: &dyn StateStore,
    patch: Map<String, Value>,
) -> Result<Map<String, Value>, StoreError> {
    let mut current = get_settings(store).await?;
    for (k, v) in patch {
        current.insert(k, v);
    }
    let encoded = serde_json::to_string(&Value::Object(current.clone()))?;
    store.set_config("settings", &encoded).await?;
    Ok(current)
}

async fn safe_status(state: &AppState, name: &str) -> SandboxState {
    state
        .driver
        .status(name)
        .await
        .unwrap_or(SandboxState::Missing)
}

const CORE_UNREACHABLE: &str = "The sandbox is on, but Cloudroom Core is unreachable.";
const LXD_UNREACHABLE: &str = "Cloudroom could not check the sandbox in LXD.";
const UNASSIGNED_SANDBOX: &str = "The sandbox exists in LXD, but Cloudroom has no matching thread record.";

async fn core_is_ready(state: &AppState, rec: &SandboxRecord) -> bool {
    async {
        let response = state.http
            .get(format!("http://127.0.0.1:{}/v1/health", rec.core_port.get()))
            .bearer_auth(&rec.core_token)
            .timeout(Duration::from_secs(1))
            .send().await?.error_for_status()?;
        Ok::<_, reqwest::Error>(response.json::<Value>().await?["status"] == "ready")
    }.await.unwrap_or(false)
}

async fn observe_sandbox<'a>(
    state: &AppState,
    thread: &str,
    record: Option<&'a SandboxRecord>,
) -> SandboxViewState<'a> {
    let name = record.map(|r| r.sandbox_name.clone()).unwrap_or_else(|| sandbox_name_for_thread(thread));
    let generation = record.map_or(1, |r| r.generation);
    match (state.driver.status(&name).await, record) {
        (Ok(SandboxState::Running), Some(rec)) if core_is_ready(state, rec).await => {
            SandboxViewState::Awake { record: rec, startup: None }
        }
        (Ok(SandboxState::Running), Some(_)) => SandboxViewState::Failed { generation, issue: CORE_UNREACHABLE },
        (Ok(SandboxState::Stopped), Some(rec)) => SandboxViewState::Asleep(Some(rec)),
        (Ok(SandboxState::Missing), _) => SandboxViewState::New,
        (Ok(_), None) => SandboxViewState::Failed { generation, issue: UNASSIGNED_SANDBOX },
        (Err(_), _) => SandboxViewState::Failed { generation, issue: LXD_UNREACHABLE },
    }
}

fn observed_lxc_state(status: SandboxState) -> LxcObservedState {
    match status {
        SandboxState::Missing => LxcObservedState::Missing,
        SandboxState::Stopped => LxcObservedState::Stopped,
        SandboxState::Running => LxcObservedState::Running,
    }
}

async fn wait_for_core(state: &AppState, rec: &SandboxRecord) -> bool {
    if state.core_ready_timeout.is_zero() {
        return true;
    }
    tokio::time::timeout(state.core_ready_timeout, async {
        while !core_is_ready(state, rec).await {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .is_ok()
}

async fn build_core_env(
    config: &BridgeConfig,
    store: &dyn StateStore,
    store_id: &str,
    core_token: &str,
    secrets: Option<&[String]>,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut env = BTreeMap::new();
    let saved = store.list_env_secrets().await?;
    for (k, v) in saved {
        let allowed = match secrets {
            None => true,
            Some(list) => list.iter().any(|entry| entry == &k),
        };
        if allowed {
            env.insert(k, v);
        }
    }
    // Inject GH_TOKEN from saved native "github" login if not explicitly overridden by env_secret
    if !env.contains_key("GH_TOKEN") {
        let gh_allowed = match secrets {
            None => true,
            Some(list) => list.iter().any(|entry| entry == "GH_TOKEN"),
        };
        if gh_allowed
            && let Ok(logins) = store.list_logins().await
            && let Some(raw_gh) = logins.get("github")
            && let Some(parsed) = parse_github_login(raw_gh)
        {
            env.insert("GH_TOKEN".to_owned(), parsed.token);
        }
    }
    env.insert("CLOUDROOM_LISTEN".to_owned(), "127.0.0.1:9840".to_owned());
    env.insert("CLOUDROOM_STORE".to_owned(), store_id.to_owned());
    env.insert(
        "CLOUDROOM_STATE_DIR".to_owned(),
        "/var/lib/cloudroom/history".to_owned(),
    );
    env.insert(
        "CLOUDROOM_ACCOUNT_HOME".to_owned(),
        "/home/cloudroom-agent".to_owned(),
    );
    env.insert(
        "CLOUDROOM_API_URL".to_owned(),
        config.core_callback_url.clone(),
    );
    env.insert("CLOUDROOM_TOKEN".to_owned(), core_token.to_owned());
    env.insert("CLOUDROOM_LOCAL_HISTORY".to_owned(), "1".to_owned());
    Ok(env)
}

struct ParsedGithubLogin {
    token: String,
    name: Option<String>,
    email: Option<String>,
    login: Option<String>,
    avatar_url: Option<String>,
    missing_workflow_scope: Option<bool>,
}

fn parse_github_login(val: &Value) -> Option<ParsedGithubLogin> {
    let owned: Value;
    let obj = if let Some(m) = val.as_object() {
        m
    } else {
        let s = val.as_str()?;
        owned = serde_json::from_str::<Value>(s).ok()?;
        owned.as_object()?
    };
    let token = obj
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let str_opt = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    Some(ParsedGithubLogin {
        token,
        name: str_opt("name"),
        email: str_opt("email"),
        login: str_opt("login"),
        avatar_url: str_opt("avatarUrl").or_else(|| str_opt("avatar_url")),
        missing_workflow_scope: obj.get("missingWorkflowScope").and_then(Value::as_bool),
    })
}

async fn fetch_github_profile(
    client: &reqwest::Client,
    token: &str,
) -> Option<(String, Option<String>, Option<String>, bool)> {
    let resp = client
        .get("https://api.github.com/user")
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "cloudroom-selfhost")
        .header("Authorization", format!("Bearer {token}"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let scopes = resp
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let missing_workflow = scopes
        .as_deref()
        .map(|s| {
            !s.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("workflow"))
        })
        .unwrap_or(false);
    let body: Value = resp.json().await.ok()?;
    let login = body.get("login").and_then(Value::as_str)?.to_owned();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let avatar_url = body
        .get("avatar_url")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Some((login, name, avatar_url, missing_workflow))
}

fn parse_iso8601_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(secs * 1_000)
}

fn is_valid_github_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && !name.contains('/')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn format_gh_hosts_yaml(login: &str, token: &str) -> String {
    let safe_user = login.replace(['\r', '\n', '"', '\''], "");
    let safe_tok = token.replace(['\r', '\n'], "");
    format!(
        "github.com:\n    git_protocol: https\n    users:\n        {safe_user}:\n            oauth_token: {safe_tok}\n    user: {safe_user}\n    oauth_token: {safe_tok}\n"
    )
}

fn format_git_config(name: Option<&str>, email: Option<&str>) -> String {
    let mut out = String::new();
    if name.is_some() || email.is_some() {
        out.push_str("[user]\n");
        if let Some(n) = name {
            out.push_str(&format!("\tname = {}\n", n.replace(['\r', '\n'], "")));
        }
        if let Some(e) = email {
            out.push_str(&format!("\temail = {}\n", e.replace(['\r', '\n'], "")));
        }
    }
    out.push_str("[credential \"https://github.com\"]\n\thelper =\n\thelper = !/usr/local/bin/gh auth git-credential\n");
    out.push_str("[credential \"https://gist.github.com\"]\n\thelper =\n\thelper = !/usr/local/bin/gh auth git-credential\n");
    out
}

async fn inject_saved_logins(state: &AppState, sandbox_name: &str) {
    let Ok(logins) = state.store.list_logins().await else {
        return;
    };
    if logins.is_empty() {
        return;
    }
    let _ = state
        .driver
        .exec(
            sandbox_name,
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "cd /home/cloudroom-agent && \
                 install -d -m 0700 -o cloudroom-agent -g cloudroom-agent \
                   .config .config/gh .config/cursor .codex .claude .gemini .gemini/antigravity-cli \
                   .local .local/share .local/share/opencode .local/share/devin .pi .pi/agent \
                   .hermes .kimi-code .kimi-code/credentials .agent-zero \
                   .a0lite .a0lite/config .a0lite/config/.a0lite .omp .omp/agent && \
                 install -d -m 0700 -o cloudroom -g cloudroom /var/lib/cloudroom/history".to_owned(),
            ],
            ExecOptions::default(),
        )
        .await;
    let mut pushed_any = false;
    for (name, val) in logins {
        let decoded: Option<Value> = val.as_str().and_then(|raw| serde_json::from_str(raw).ok());
        let payload = decoded.as_ref().unwrap_or(&val);
        let mut files: Vec<(String, String, &str)> = Vec::new();
        let (path, content): (&str, Option<String>) = match name.as_str() {
            "github" => {
                if let Some(parsed) = parse_github_login(&val) {
                    let user = parsed
                        .login
                        .as_deref()
                        .or(parsed.name.as_deref())
                        .unwrap_or("github-user");
                    files.push((
                        "/home/cloudroom-agent/.gitconfig".to_owned(),
                        format_git_config(parsed.name.as_deref(), parsed.email.as_deref()),
                        "0644",
                    ));
                    (
                        "/home/cloudroom-agent/.config/gh/hosts.yml",
                        Some(format_gh_hosts_yaml(user, &parsed.token)),
                    )
                } else {
                    continue;
                }
            }
            "codex" => (
                "/home/cloudroom-agent/.codex/auth.json",
                val.as_str().map(ToOwned::to_owned).or_else(|| serde_json::to_string(&val).ok()),
            ),
            "claude" => {
                if let Some(obj) = payload.as_object() {
                    if let Some(tok) = obj.get("token").and_then(Value::as_str) {
                        let plan = obj.get("plan").and_then(Value::as_str).unwrap_or("");
                        (
                            "/var/lib/cloudroom/history/claude-oauth-token",
                            Some(format!("{tok}\n{plan}\n")),
                        )
                    } else if let Some(key) = obj.get("apiKey").and_then(Value::as_str) {
                        (
                            "/var/lib/cloudroom/history/claude-api-key",
                            Some(format!("{key}\n")),
                        )
                    } else {
                        (
                            "/home/cloudroom-agent/.claude/.credentials.json",
                            serde_json::to_string(payload).ok(),
                        )
                    }
                } else {
                    (
                        "/home/cloudroom-agent/.claude/.credentials.json",
                        val.as_str().map(ToOwned::to_owned),
                    )
                }
            }
            "opencode" => (
                "/home/cloudroom-agent/.local/share/opencode/auth.json",
                val.as_str().map(ToOwned::to_owned).or_else(|| serde_json::to_string(&val).ok()),
            ),
            "pi" => (
                "/home/cloudroom-agent/.pi/agent/auth.json",
                val.as_str().map(ToOwned::to_owned).or_else(|| serde_json::to_string(&val).ok()),
            ),
            "antigravity" => {
                if let Some(obj) = payload.as_object() {
                    if let Some(cat) = obj
                        .get("catalog")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        files.push((
                            "/home/cloudroom-agent/.gemini/antigravity-cli/cloudroom-models".to_owned(),
                            format!("{}\n", cat.trim_end()),
                            "0640",
                        ));
                    }
                    if let Some(api_key) = obj.get("apiKey").and_then(Value::as_str) {
                        (
                            "/home/cloudroom-agent/.gemini/antigravity-cli/cloudroom-api-key",
                            Some(api_key.to_owned()),
                        )
                    } else if let Some(oauth) = obj.get("oauth") {
                        (
                            "/home/cloudroom-agent/.gemini/antigravity-cli/antigravity-oauth-token",
                            serde_json::to_string(oauth).ok(),
                        )
                    } else {
                        (
                            "/home/cloudroom-agent/.gemini/antigravity-cli/antigravity-oauth-token",
                            serde_json::to_string(payload).ok(),
                        )
                    }
                } else {
                    (
                        "/home/cloudroom-agent/.gemini/antigravity-cli/antigravity-oauth-token",
                        val.as_str().map(ToOwned::to_owned),
                    )
                }
            }
            "cursor" => (
                "/home/cloudroom-agent/.config/cursor/auth.json",
                val.as_str().map(ToOwned::to_owned).or_else(|| serde_json::to_string(&val).ok()),
            ),
            "hermes" | "devin" | "kimi" | "agent-zero" | "omp" | "a0lite" => {
                files.extend(portable_login_files(&name, payload));
                ("", None)
            }
            _ => continue,
        };
        if let Some(text) = content.filter(|s| !s.is_empty()) {
            files.push((path.to_owned(), text, "0600"));
        }
        for (path, text, mode) in files {
            match state.driver.push_file(sandbox_name, &path, text.into_bytes(), Some(mode), None, None).await {
                Ok(()) => pushed_any = true,
                Err(err) => tracing::warn!(
                    sandbox = sandbox_name,
                    path,
                    error = %err,
                    "failed to inject saved login file"
                ),
            }
        }
    }
    if pushed_any {
        let _ = state
            .driver
            .exec(
                sandbox_name,
                vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "chown -R cloudroom-agent:cloudroom-agent /home/cloudroom-agent/.codex /home/cloudroom-agent/.claude /home/cloudroom-agent/.gemini /home/cloudroom-agent/.local/share/opencode /home/cloudroom-agent/.pi /home/cloudroom-agent/.config /home/cloudroom-agent/.gitconfig /home/cloudroom-agent/.local/share/devin /home/cloudroom-agent/.hermes/auth.json /home/cloudroom-agent/.hermes/.env /home/cloudroom-agent/.hermes/config.yaml /home/cloudroom-agent/.kimi-code /home/cloudroom-agent/.agent-zero /home/cloudroom-agent/.a0lite/config /home/cloudroom-agent/.omp/agent 2>/dev/null || true; chown cloudroom:cloudroom /var/lib/cloudroom/history/claude-oauth-token /var/lib/cloudroom/history/claude-api-key 2>/dev/null || true".to_owned(),
                ],
                ExecOptions::default(),
            )
            .await;
    }
}

// Match the portable file payloads in upstream gui's cloudroom/sandboxes.ts.
fn portable_login_files(name: &str, payload: &Value) -> Vec<(String, String, &'static str)> {
    let mut files = Vec::new();
    let mut add = |path: &str, content: &str| {
        if !content.trim().is_empty() {
            files.push((format!("/home/cloudroom-agent/{path}"), content.to_owned(), "0600"));
        }
    };
    let fields: &[(&str, &str)] = match name {
        "hermes" => &[
            ("auth", ".hermes/auth.json"),
            ("env", ".hermes/.env"),
            ("config", ".hermes/config.yaml"),
        ],
        "devin" => &[("credentials", ".local/share/devin/credentials.toml")],
        "kimi" => &[("config", ".kimi-code/config.toml")],
        "omp" => &[("config", ".omp/agent/config.yml"), ("models", ".omp/agent/models.yml")],
        "a0lite" => &[
            ("config", ".a0lite/config/.a0lite/config.json"),
            ("env", ".a0lite/config/.a0lite/.env"),
        ],
        _ => &[],
    };
    for (field, path) in fields {
        if let Some(content) = payload[field].as_str() {
            add(path, content);
        }
    }
    if name == "kimi" && let Some(tokens) = payload["credentials"].as_object() {
        for (file, token) in tokens {
            if file.starts_with("kimi-code") && file.ends_with(".json")
                && crate::core_api::sanitize_segment(file).is_some()
                && let Some(token) = token.as_str()
            {
                add(&format!(".kimi-code/credentials/{file}"), token);
            }
        }
    }
    if name == "agent-zero" && let Some(host) = payload["host"].as_str()
        && !host.is_empty() && !host.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\'' | '"' | '#' | '\\' | '`' | '$'))
    {
        add(".agent-zero/.env", &format!("AGENT_ZERO_HOST={host}\n"));
        if let Some(cookies) = payload["cookies"].as_array() {
            add(".agent-zero/session_cookies.json", &json!({"hosts": {(host): cookies}}).to_string());
        }
    }
    files
}

async fn wake_lock_for(state: &AppState, thread: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = state.wake_locks.lock().await;
    map.entry(thread.to_owned())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

async fn ensure_sandbox_awake(
    state: &AppState,
    thread: &str,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let lock = wake_lock_for(state, thread).await;
    let _guard = lock.lock().await;

    let started = Instant::now();
    let existing = state
        .store
        .get_sandbox(thread)
        .await
        .map_err(|e| e.to_string())?;
    let sandbox_name = existing
        .as_ref()
        .map(|r| r.sandbox_name.clone())
        .unwrap_or_else(|| sandbox_name_for_thread(thread));
    let status = state
        .driver
        .status(&sandbox_name)
        .await
        .map_err(|_| LXD_UNREACHABLE.to_owned())?;
    let plan = resolve_wake_plan(existing.is_some(), observed_lxc_state(status));

    let (mut record, source, target_session) = match (plan, existing) {
        (SandboxWakePlan::OrphanedExisting(_), _) => {
            return Ok((
                StatusCode::OK,
                build_view(
                    thread,
                    SandboxViewState::Failed {
                        generation: 1,
                        issue: UNASSIGNED_SANDBOX,
                    },
                ),
            ));
        }
        (SandboxWakePlan::Reuse, Some(mut rec)) => {
            let next_session = non_empty_str(body.get("session"))
                .or_else(|| rec.session_id().map(ToOwned::to_owned));
            if let Some(p) = non_empty_str(body.get("parent")) {
                rec.parent_thread_id = Some(p);
            }
            rec.desired_state = DesiredSandboxState::Running;
            rec.lifecycle = SandboxLifecycle::Running(next_session.clone());
            rec.updated_at_ms = now_ms();
            (rec, WakeSource::Reuse, next_session)
        }
        (SandboxWakePlan::Resume, Some(mut rec)) => {
            crate::reaper::enforce_max_running(state, thread).await;
            state
                .driver
                .start(&sandbox_name)
                .await
                .map_err(|e| e.to_string())?;
            inject_saved_logins(state, &sandbox_name).await;
            let next_session = non_empty_str(body.get("session"))
                .or_else(|| rec.session_id().map(ToOwned::to_owned));
            if let Some(p) = non_empty_str(body.get("parent")) {
                rec.parent_thread_id = Some(p);
            }
            rec.desired_state = DesiredSandboxState::Running;
            rec.lifecycle = SandboxLifecycle::Running(next_session.clone());
            rec.updated_at_ms = now_ms();
            (rec, WakeSource::Resume, next_session)
        }
        (SandboxWakePlan::CreateFromTemplate, existing) => {
            crate::reaper::enforce_max_running(state, thread).await;
            let used_ports: Vec<u16> = state
                .store
                .list_sandboxes()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|s| s.core_port.get())
                .collect();
            let core_token = random_hex_32().map_err(|e| e.to_string())?;
            let store_id = existing
                .as_ref()
                .map(|r| r.store_id.clone())
                .unwrap_or_else(|| make_store_id(thread));
            let secrets = existing
                .as_ref()
                .map(|r| r.secrets.clone())
                .unwrap_or_else(|| parse_secrets_field(body.get("secrets")));
            let environment_id = existing
                .as_ref()
                .and_then(|r| r.environment_id.clone())
                .or_else(|| non_empty_str(body.get("environment_id")));
            let allow_mac = existing
                .as_ref()
                .map(|r| r.allow_mac)
                .unwrap_or_else(|| body.get("allow_mac").and_then(Value::as_bool).unwrap_or(true));
            let attach_gpu = existing
                .as_ref()
                .map(|r| r.gpu_attached)
                .unwrap_or(state.config.attach_gpu_by_default);

            let core_env = build_core_env(
                &state.config,
                state.store.as_ref(),
                &store_id,
                &core_token,
                secrets.as_deref(),
            )
            .await
            .map_err(|e| e.to_string())?;

            let mut labels = BTreeMap::new();
            labels.insert("thread".to_owned(), thread.to_owned());
            labels.insert("store".to_owned(), store_id.clone());

            let template_path = state.config.template_state_path.clone();
            let template_lock = tokio::task::spawn_blocking(move || {
                crate::state_cli::lock_template_directory(&template_path, false)
            })
            .await
            .map_err(|e| e.to_string())??;
            let active_template = state.config.resolve_active_sandbox_template()?;
            let mut claimed = None;
            if !attach_gpu && let Some(spare) = crate::spare::take(state, &active_template) {
                let activate = async {
                    let env = serialize_env_file(&core_env).map_err(|e| e.to_string())?;
                    state
                        .driver
                        .push_file(
                            &spare.name,
                            CORE_ENV_PATH,
                            env.into_bytes(),
                            Some("0640"),
                            Some(0),
                            Some(0),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    inject_saved_logins(state, &spare.name).await;
                    let start = state
                        .driver
                        .exec(
                            &spare.name,
                            vec![
                                "systemctl".into(),
                                "start".into(),
                                "cloudroom.service".into(),
                            ],
                            ExecOptions {
                                timeout_ms: Some(5_000),
                                ..ExecOptions::default()
                            },
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                    if start.exit_code() != Some(0) {
                        return Err("Core service could not start in the spare".to_owned());
                    }
                    Ok::<_, String>(())
                }
                .await;
                match activate {
                    Ok(()) => claimed = Some(spare),
                    Err(error) => {
                        tracing::warn!(%error, sandbox = %spare.name, "could not claim the sandbox spare");
                        state
                            .driver
                            .delete(&spare.name)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
            let (created_name, created_port, source) = if let Some(spare) = claimed {
                (spare.name, spare.port, WakeSource::Spare)
            } else {
                let core_port = state
                    .driver
                    .allocate_port(&used_ports)
                    .await
                    .map_err(|e| e.to_string())?;
                let (name, port) = state
                    .driver
                    .create(
                        &sandbox_name,
                        crate::spare::clone_options(
                            state,
                            active_template,
                            core_port,
                            SandboxBootstrap::Thread(core_env),
                            attach_gpu,
                            labels,
                        ),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                inject_saved_logins(state, &name).await;
                (name, port, WakeSource::Template)
            };
            drop(template_lock);
            let valid_port = SandboxPort::new(created_port).map_err(|e| e.to_string())?;

            let now = now_ms();
            let initial_session = non_empty_str(body.get("session"))
                .or_else(|| existing.as_ref().and_then(|r| r.session_id().map(ToOwned::to_owned)));
            // Persist as `Provisioning` before Core readiness probing so retries never re-clone
            // over an already-created container if Core fails to start.
            let rec = SandboxRecord {
                thread_id: thread.to_owned(),
                sandbox_name: created_name,
                store_id,
                core_port: valid_port,
                core_url: format!("http://127.0.0.1:{}", valid_port.get()),
                core_token,
                parent_thread_id: non_empty_str(body.get("parent"))
                    .or_else(|| existing.as_ref().and_then(|r| r.parent_thread_id.clone())),
                environment_id,
                secrets,
                allow_mac,
                gpu_attached: attach_gpu,
                desired_state: DesiredSandboxState::Running,
                lifecycle: SandboxLifecycle::Provisioning,
                generation: existing.as_ref().map(|r| r.generation).unwrap_or(1),
                created_at_ms: existing.as_ref().map(|r| r.created_at_ms).unwrap_or(now),
                updated_at_ms: now,
            };
            (rec, source, initial_session)
        }
        (_, None) => {
            return Err(format!(
                "Invariant violation: wake plan '{plan:?}' requires an existing sandbox record."
            ));
        }
    };

    record = state
        .store
        .upsert_sandbox(record)
        .await
        .map_err(|e| e.to_string())?;
    if !wait_for_core(state, &record).await {
        return Ok((
            StatusCode::OK,
            build_view(
                thread,
                SandboxViewState::Failed {
                    generation: record.generation,
                    issue: CORE_UNREACHABLE,
                },
            ),
        ));
    }
    if matches!(record.lifecycle, SandboxLifecycle::Provisioning) {
        record.lifecycle = SandboxLifecycle::Running(target_session);
        record.updated_at_ms = now_ms();
        record = state
            .store
            .upsert_sandbox(record)
            .await
            .map_err(|e| e.to_string())?;
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    Ok((
        StatusCode::OK,
        build_view(
            thread,
            SandboxViewState::Awake {
                record: &record,
                startup: Some((source, duration_ms)),
            },
        ),
    ))
}

async fn handle_sandboxes(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    match action {
        "wake" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let state = state.clone();
            let body = body.clone();
            tokio::spawn(async move { ensure_sandbox_awake(&state, &thread, &body).await })
                .await.map_err(|e| e.to_string())?
        }
        "awake" => {
            let records = state.store.list_sandboxes().await.map_err(|e| e.to_string())?;
            let mut sandboxes = Vec::new();
            for rec in records {
                if safe_status(state, &rec.sandbox_name).await == SandboxState::Running {
                    sandboxes.push(json!({
                        "thread": rec.thread_id,
                        "origin": rec.core_url,
                        "token": rec.core_token
                    }));
                }
            }
            Ok((
                StatusCode::OK,
                json!({
                    "sandboxes": sandboxes,
                    "runs": [],
                    "recheck_ms": 15_000
                }),
            ))
        }
        "lookup" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "mode" => Ok((
            StatusCode::OK,
            json!({
                "sandboxes": true,
                "limited": false,
                "queue": null,
                "region_blocked": false,
                "capacity": null,
                "plan": "self-hosted",
                "preload": false,
                "failed_renewal": null,
                "recheck_ms": 300_000
            }),
        )),
        "usage" => Ok((StatusCode::OK, unlimited_usage_response())),
        "usage_wave" => Ok((StatusCode::OK, json!({ "wave": null }))),
        "usage_view" => Ok((
            StatusCode::OK,
            json!({
                "plan": "self-hosted",
                "credits": 0,
                "credits_limit": 999_999,
                "threads_left": 999_999,
                "threads_hour_left": 999_999,
                "rows": []
            }),
        )),
        "thread_credits" => Ok((
            StatusCode::OK,
            json!({
                "since": unix_ms_to_iso8601(now_ms()),
                "credits": 0,
                "minutes": [],
                "gpu": []
            }),
        )),
        "capabilities" => Ok((StatusCode::OK, json!({ "capabilities": null }))),
        "warm" => {
            state.refill_spare.notify_one();
            Ok((StatusCode::OK, json!({ "ok": true, "recheck_ms": 300_000 })))
        }
        "secrets" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((
                    StatusCode::OK,
                    json!({
                        "secrets": null,
                        "keys": null,
                        "allow_mac": false,
                        "mac_jobs": false,
                        "found": false,
                        "environment": null,
                        "unlockable": false
                    }),
                ));
            };
            let restricted_env = rec
                .environment_id
                .as_deref()
                .is_some_and(|s| !s.is_empty());
            let allow_mac = if restricted_env { false } else { rec.allow_mac };
            let secrets_val = if restricted_env {
                json!([])
            } else {
                json!(rec.secrets)
            };
            Ok((
                StatusCode::OK,
                json!({
                    "secrets": secrets_val,
                    "keys": rec.secrets,
                    "allow_mac": allow_mac,
                    "mac_jobs": allow_mac,
                    "found": true,
                    "environment": rec.environment_id,
                    "unlockable": rec.secrets.is_some() || !rec.allow_mac
                }),
            ))
        }
        "allow_mac" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox not found." })));
            };
            rec.allow_mac = true;
            rec.updated_at_ms = now_ms();
            state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true, "allow_mac": true })))
        }
        "unlock_access" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Sandbox not found." })));
            };
            rec.secrets = None;
            rec.allow_mac = true;
            rec.updated_at_ms = now_ms();
            state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "ok": true, "secrets": null, "allow_mac": true }),
            ))
        }
        "children" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let children: Vec<Value> = state
                .store
                .list_children(&thread)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|rec| {
                    json!({
                        "thread": rec.thread_id,
                        "sandboxName": rec.sandbox_name,
                        "coreUrl": rec.core_url,
                        "origin": rec.core_url,
                        "storeId": rec.store_id,
                        "session": rec.session_id(),
                        "parent": rec.parent_thread_id,
                        "environment": rec.environment_id,
                        "gpuAttached": rec.gpu_attached,
                        "createdAt": rec.created_at_ms,
                        "updatedAt": rec.updated_at_ms
                    })
                })
                .collect();
            Ok((StatusCode::OK, json!({ "children": children })))
        }
        "stop" | "archive" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let (desired, view) = if action == "archive" {
                (DesiredSandboxState::Archived, SandboxViewState::Archived)
            } else {
                (DesiredSandboxState::Stopped, SandboxViewState::Asleep(None))
            };
            if let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                let status = safe_status(state, &rec.sandbox_name).await;
                if status == SandboxState::Running {
                    state
                        .driver
                        .stop(&rec.sandbox_name, false)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let next_lifecycle = rec.lifecycle.clone().after_stop(observed_lxc_state(status));
                state
                    .store
                    .update_sandbox_state(&thread, desired, next_lifecycle)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "restore" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "delete" | "remove" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            if let Some(rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                let status = safe_status(state, &rec.sandbox_name).await;
                if status == SandboxState::Running {
                    state
                        .driver
                        .stop(&rec.sandbox_name, true)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                if status != SandboxState::Missing {
                    state
                        .driver
                        .delete(&rec.sandbox_name)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                state.store.delete_sandbox(&thread).await.map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, build_view(&thread, SandboxViewState::Deleted)))
        }
        "label" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            if let Some(mut rec) = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())? {
                if let Some(s) = non_empty_str(body.get("session")) {
                    rec.lifecycle = rec.lifecycle.with_session(Some(s));
                }
                if body.get("parent") == Some(&Value::Null) {
                    rec.parent_thread_id = None;
                } else if let Some(p) = non_empty_str(body.get("parent")) {
                    rec.parent_thread_id = Some(p);
                }
                rec.updated_at_ms = now_ms();
                state.store.upsert_sandbox(rec).await.map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, json!({ "saved": true })))
        }
        "threads" => {
            let sandboxes = state.store.list_sandboxes().await.map_err(|e| e.to_string())?;
            let threads: Vec<Value> = sandboxes
                .into_iter()
                .map(|rec| {
                    let created_iso = unix_ms_to_iso8601(rec.created_at_ms);
                    let updated_iso = unix_ms_to_iso8601(rec.updated_at_ms);
                    json!({
                        "thread": rec.thread_id,
                        "session": normalize_session_id(rec.session_id(), &rec.store_id),
                        "project": "personal",
                        "project_name": null,
                        "repository": null,
                        "title": null,
                        "state": "open",
                        "sandbox": rec.sandbox_name,
                        "harness": null,
                        "model": null,
                        "reasoning": null,
                        "parent": rec.parent_thread_id,
                        "parent_state": null,
                        "loop": false,
                        "pinned_at": null,
                        "created_at": created_iso,
                        "woke_at": updated_iso,
                        "updated_at": updated_iso
                    })
                })
                .collect();
            Ok((
                StatusCode::OK,
                json!({
                    "threads": threads,
                    "next": "",
                    "more": false,
                    "recheck_ms": 60_000,
                    "recheck_offline_ms": 600_000
                }),
            ))
        }
        "records" => Ok((StatusCode::OK, json!({ "records": [], "more": false }))),
        "local" => Ok((StatusCode::OK, json!({ "saved": true }))),
        "move" => {
            let Some(thread) = non_empty_str(body.get("thread")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing thread id." })));
            };
            let lock = wake_lock_for(state, &thread).await;
            let _guard = lock.lock().await;
            let rec = state.store.get_sandbox(&thread).await.map_err(|e| e.to_string())?;
            let view = observe_sandbox(state, &thread, rec.as_ref()).await;
            Ok((StatusCode::OK, build_view(&thread, view)))
        }
        "from_copy" | "codex" => Ok((StatusCode::OK, json!({ "ok": true }))),
        "github" => {
            if let Some(thread) = non_empty_str(body.get("thread"))
                && let Ok(Some(rec)) = state.store.get_sandbox(&thread).await
                && safe_status(state, &rec.sandbox_name).await == SandboxState::Running
            {
                inject_saved_logins(state, &rec.sandbox_name).await;
            }
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        _ => {
            let label = if action.is_empty() { "(empty)" } else { action };
            Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": format!("Unknown sandbox action: {label}") }),
            ))
        }
    }
}

async fn handle_vps(_state: &AppState, body: &Map<String, Value>) -> Result<Value, String> {
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");

    if action == "code" {
        return Ok(json!({ "code": "SELFHOST", "expiresAt": null }));
    }

    // Report VPS as disconnected so the UI treats this self-hosted LXD backend as native "Cloud"
    // rather than labeling threads as "VPS".
    Ok(json!({
        "connected": false,
        "name": null,
        "useForCloud": false,
        "fallback": false,
        "busy": null,
        "state": "disconnected",
        "critical": null,
        "health": null
    }))
}

fn decode_jwt_claims(jwt: &str) -> Option<Value> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn handle_codex_accounts(
    store: &dyn StateStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("list");
    let settings = get_settings(store).await.map_err(|e| e.to_string())?;
    let stored = settings
        .get("codexAccounts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut selected: Option<String> = stored
        .get("selected")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut accounts: Vec<Value> = stored
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut mutated = false;
    match action {
        "list" => {}
        "add" => {
            let Some(tokens) = body.get("tokens").and_then(Value::as_object) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing tokens." })));
            };
            let Some(access_token) = non_empty_str(tokens.get("access_token")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing access_token." })));
            };
            let refresh_token = non_empty_str(tokens.get("refresh_token")).unwrap_or_default();
            let id_token = non_empty_str(tokens.get("id_token")).unwrap_or_default();
            let claims = decode_jwt_claims(&id_token).or_else(|| decode_jwt_claims(&access_token));
            let email = claims
                .as_ref()
                .and_then(|c| c.get("email"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let auth_claim = claims
                .as_ref()
                .and_then(|c| c.get("https://api.openai.com/auth"));
            let plan = auth_claim
                .and_then(|a| a.get("chatgpt_plan_type"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let account_id = auth_claim
                .and_then(|a| a.get("chatgpt_account_id"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let expires_at = claims
                .as_ref()
                .and_then(|c| c.get("exp"))
                .and_then(Value::as_i64)
                .map(|s| s * 1000);
            let id = format!("cdx_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let name = non_empty_str(body.get("name")).or_else(|| email.clone());

            accounts.push(json!({
                "id": id,
                "name": name,
                "email": email,
                "plan": plan,
                "accountId": account_id,
                "error": Value::Null,
                "accessToken": access_token,
                "refreshToken": refresh_token,
                "idToken": id_token,
                "expiresAt": expires_at,
            }));
            if body.get("use").and_then(Value::as_bool).unwrap_or(false) || selected.is_none() {
                selected = Some(id);
            }
            let auth_json = json!({
                "tokens": {
                    "access_token": access_token,
                    "refresh_token": refresh_token,
                    "id_token": id_token,
                    "account_id": account_id,
                }
            });
            let _ = store.set_login("codex", &auth_json.to_string()).await;
            mutated = true;
        }
        "use" => {
            selected = non_empty_str(body.get("id"));
            if let Some(sel) = selected.as_deref()
                && let Some(acct) = accounts.iter().find(|a| a.get("id").and_then(Value::as_str) == Some(sel))
            {
                let auth_json = json!({
                    "tokens": {
                        "access_token": acct.get("accessToken").and_then(Value::as_str).unwrap_or(""),
                        "refresh_token": acct.get("refreshToken").and_then(Value::as_str).unwrap_or(""),
                        "id_token": acct.get("idToken").and_then(Value::as_str).unwrap_or(""),
                        "account_id": acct.get("accountId").and_then(Value::as_str),
                    }
                });
                let _ = store.set_login("codex", &auth_json.to_string()).await;
            }
            mutated = true;
        }
        "remove" => {
            if let Some(id) = non_empty_str(body.get("id")) {
                accounts.retain(|a| a.get("id").and_then(Value::as_str) != Some(id.as_str()));
                if selected.as_deref() == Some(id.as_str()) {
                    selected = accounts
                        .first()
                        .and_then(|a| a.get("id"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                }
                mutated = true;
            }
        }
        "rename" => {
            if let Some(id) = non_empty_str(body.get("id")) {
                let next_name = non_empty_str(body.get("name"));
                for acct in &mut accounts {
                    if acct.get("id").and_then(Value::as_str) == Some(id.as_str())
                        && let Some(obj) = acct.as_object_mut()
                    {
                        obj.insert("name".to_owned(), json!(next_name));
                        mutated = true;
                    }
                }
            }
        }
        "move" => {
            if let Some(id) = non_empty_str(body.get("id"))
                && let Some(idx) = accounts
                    .iter()
                    .position(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str()))
            {
                let dir = body.get("direction").and_then(Value::as_str).unwrap_or("");
                if dir == "up" && idx > 0 {
                    accounts.swap(idx, idx - 1);
                    mutated = true;
                } else if dir == "down" && idx + 1 < accounts.len() {
                    accounts.swap(idx, idx + 1);
                    mutated = true;
                }
            }
        }
        _ => {}
    }

    if mutated {
        let mut patch = Map::new();
        patch.insert(
            "codexAccounts".to_owned(),
            json!({ "selected": selected, "accounts": accounts }),
        );
        patch_settings(store, patch)
            .await
            .map_err(|e| e.to_string())?;
    }

    let public_accounts: Vec<Value> = accounts
        .iter()
        .filter_map(|a| {
            let access_token = a.get("accessToken").and_then(Value::as_str)?;
            if access_token.is_empty() {
                return None;
            }
            Some(json!({
                "id": a.get("id").and_then(Value::as_str).unwrap_or(""),
                "name": a.get("name").cloned().unwrap_or(Value::Null),
                "email": a.get("email").cloned().unwrap_or(Value::Null),
                "plan": a.get("plan").cloned().unwrap_or(Value::Null),
                "accountId": a.get("accountId").cloned().unwrap_or(Value::Null),
                "error": a.get("error").cloned().unwrap_or(Value::Null),
                "accessToken": access_token,
                "expiresAt": a.get("expiresAt").cloned().unwrap_or(Value::Null),
            }))
        })
        .collect();

    Ok((
        StatusCode::OK,
        json!({
            "selected": selected,
            "accounts": public_accounts,
        }),
    ))
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn extract_agy_sign_in_url(output: &str) -> Option<String> {
    let clean = strip_ansi_escapes(output);
    let mut rest = clean.as_str();
    while let Some(idx) = rest.find("https://") {
        let candidate_slice = &rest[idx..];
        let end = candidate_slice
            .find(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"' || c == '\'')
            .unwrap_or(candidate_slice.len());
        let url = &candidate_slice[..end];
        if let Ok(parsed) = reqwest::Url::parse(url)
            && matches!(
                parsed.host_str(),
                Some("accounts.google.com") | Some("antigravity.google")
            )
            && end < candidate_slice.len()
        {
            return Some(url.to_owned());
        }
        rest = &candidate_slice[8..];
    }
    None
}

async fn cleanup_agy_run(mut run: AgyLoginRun) {
    drop(run.stdin.take());
    let _ = run.child.kill().await;
    let _ = tokio::fs::remove_dir_all(&run.home_dir).await;
}

const AGY_LEVEL_ORDER: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

fn strip_effort_suffix_from_label(label: &str) -> String {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind(" (")
        && trimmed.ends_with(')')
    {
        let inner = trimmed[open + 2..trimmed.len() - 1].to_ascii_lowercase();
        if matches!(
            inner.as_str(),
            "none" | "low" | "medium" | "high" | "xhigh" | "extra" | "extra high" | "max"
        ) {
            return trimmed[..open].trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn parse_agy_models_to_catalog(output: &str) -> Option<String> {
    let mut raw_rows: Vec<(String, String)> = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.rsplit('\r').next().unwrap_or(raw_line).trim();
        let Some((id_raw, label_raw)) = line.split_once('\t') else {
            continue;
        };
        let id = id_raw.trim();
        let label = label_raw.trim();
        if id.is_empty() || label.is_empty() || id.contains(char::is_whitespace) {
            continue;
        }
        raw_rows.push((id.to_owned(), label.to_owned()));
    }
    if raw_rows.is_empty() {
        return None;
    }

    let mut families: Vec<(String, String, Vec<String>)> = Vec::new();
    for (id, label) in &raw_rows {
        let (family, level) = id
            .rsplit_once('-')
            .filter(|(_, lvl)| AGY_LEVEL_ORDER.contains(lvl))
            .map_or((id.as_str(), "none"), |(base, lvl)| {
                let grouped = raw_rows.iter().any(|(other, _)| {
                    other != id
                        && other
                            .rsplit_once('-')
                            .is_some_and(|(name, l)| name == base && AGY_LEVEL_ORDER.contains(&l))
                });
                (if grouped { base } else { id.as_str() }, lvl)
            });

        if let Some((_, _, levels)) = families.iter_mut().find(|(f, _, _)| f == family) {
            if !levels.iter().any(|l| l == level) {
                levels.push(level.to_owned());
            }
        } else {
            let clean_label = if level == "none" {
                label.clone()
            } else {
                strip_effort_suffix_from_label(label)
            };
            families.push((family.to_owned(), clean_label, vec![level.to_owned()]));
        }
    }

    let mut lines = Vec::with_capacity(families.len());
    for (family, display_name, mut levels) in families {
        levels.sort_by_key(|l| {
            AGY_LEVEL_ORDER
                .iter()
                .position(|k| *k == l.as_str())
                .unwrap_or(usize::MAX)
        });
        let selected = if levels.iter().any(|l| l == "high") {
            "high".to_owned()
        } else {
            levels.first().cloned().unwrap_or_else(|| "none".to_owned())
        };
        lines.push(format!(
            "{family}\t{display_name}\t{}\t{selected}",
            levels.join(",")
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

async fn probe_antigravity_catalog(oauth: &Value) -> Option<String> {
    let agy_bin = ["/usr/local/bin/agy", "/home/cloudroom/.local/bin/agy"]
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())?;
    let token_json = serde_json::to_string(oauth).ok()?;
    let tmp_home = PathBuf::from(format!("/tmp/cloudroom-agy-catalog-{}", Uuid::new_v4()));
    let agy_dir = tmp_home.join(".gemini").join("antigravity-cli");
    if tokio::fs::create_dir_all(&agy_dir).await.is_err() {
        return None;
    }
    let token_path = agy_dir.join("antigravity-oauth-token");
    if tokio::fs::write(&token_path, token_json.as_bytes())
        .await
        .is_err()
    {
        let _ = tokio::fs::remove_dir_all(&tmp_home).await;
        return None;
    }

    let out = tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(agy_bin)
            .arg("models")
            .env("HOME", &tmp_home)
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&tmp_home).await;

    let Ok(Ok(output)) = out else {
        return None;
    };
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_agy_models_to_catalog(&text)
}

async fn handle_antigravity(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    match action {
        "status" | "refresh" => {
            let logins = store.list_logins().await.map_err(|e| e.to_string())?;
            if let Some(saved) = logins.get("antigravity") {
                let email = saved
                    .get("email")
                    .or_else(|| saved.get("oauth").and_then(|o| o.get("id_token_email")))
                    .or_else(|| saved.get("oauth").and_then(|o| o.get("email")))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let mut catalog = saved
                    .get("catalog")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned);
                if (action == "refresh" || catalog.is_none())
                    && let Some(oauth) = saved.get("oauth")
                    && let Some(probed) = probe_antigravity_catalog(oauth).await
                {
                    let mut updated = saved.clone();
                    if let Some(obj) = updated.as_object_mut() {
                        obj.insert("catalog".to_owned(), Value::String(probed.clone()));
                        let _ = store.set_login("antigravity", &updated.to_string()).await;
                    }
                    catalog = Some(probed);
                }
                Ok((
                    StatusCode::OK,
                    json!({
                        "connected": true,
                        "email": email,
                        "catalog": catalog,
                        "refreshDue": false,
                    }),
                ))
            } else {
                Ok((
                    StatusCode::OK,
                    json!({
                        "connected": false,
                        "email": Value::Null,
                        "catalog": Value::Null,
                        "refreshDue": false,
                    }),
                ))
            }
        }
        "begin" => {
            // Reap stale sign-in attempts older than 10 minutes
            {
                let mut map = state.agy_logins.lock().await;
                let stale: Vec<String> = map
                    .iter()
                    .filter(|(_, run)| run.started_at.elapsed() > Duration::from_secs(600))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in stale {
                    if let Some(run) = map.remove(&k) {
                        tokio::spawn(cleanup_agy_run(run));
                    }
                }
            }

            let agy_bin = ["/usr/local/bin/agy", "/home/cloudroom/.local/bin/agy"]
                .into_iter()
                .find(|p| std::path::Path::new(p).is_file())
                .ok_or_else(|| "Antigravity CLI (agy) is not installed on this server.".to_owned())?;

            let ticket = Uuid::new_v4().to_string();
            let home_dir = PathBuf::from(format!("/tmp/cloudroom-agy-login-{ticket}"));
            tokio::fs::create_dir_all(&home_dir)
                .await
                .map_err(|e| format!("failed to create agy login temp dir: {e}"))?;

            // Exact upstream mechanism from cloudroom/gui/plugins/accounts/src/antigravity.ts:
            // runs official `agy acp --login --disable-telemetry` inside a PTY via `script`.
            let script_cmd = "cat | /usr/bin/script -q -c 'stty cols 4000 2>/dev/null; exec \"$AGY_BIN\" acp --login --disable-telemetry' /dev/null";
            let mut cmd = Command::new("/bin/sh");
            #[cfg(unix)]
            cmd.process_group(0);
            let mut child = cmd
                .arg("-c")
                .arg(script_cmd)
                .env("HOME", &home_dir)
                .env("AGY_BIN", agy_bin)
                .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0")
                .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("Could not start Antigravity CLI: {e}"))?;

            let stdin = child.stdin.take();
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "Missing agy stdout pipe".to_owned())?;

            let mut acc = String::new();
            let mut buf = [0u8; 4096];
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut found_url: Option<String> = None;

            while Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, stdout.read(&mut buf)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if acc.len() > 32_768 {
                            let trim = acc.len() - 32_768;
                            acc.drain(..trim);
                        }
                        if let Some(url) = extract_agy_sign_in_url(&acc) {
                            found_url = Some(url);
                            break;
                        }
                    }
                    Ok(Err(_)) | Err(_) => break,
                }
            }

            // Keep draining stdout in the background so agy never blocks on a full pipe.
            tokio::spawn(async move {
                let mut drain = [0u8; 2048];
                while let Ok(n) = stdout.read(&mut drain).await {
                    if n == 0 {
                        break;
                    }
                }
            });

            let Some(url) = found_url else {
                cleanup_agy_run(AgyLoginRun {
                    child,
                    stdin,
                    home_dir,
                    started_at: Instant::now(),
                })
                .await;
                return Ok((
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": "Antigravity did not show its Google sign-in link. Try again." }),
                ));
            };

            state.agy_logins.lock().await.insert(
                ticket.clone(),
                AgyLoginRun {
                    child,
                    stdin,
                    home_dir,
                    started_at: Instant::now(),
                },
            );

            Ok((
                StatusCode::OK,
                json!({
                    "ticket": ticket,
                    "url": url,
                }),
            ))
        }
        "complete" => {
            let Some(ticket) = non_empty_str(body.get("ticket")) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing sign-in ticket. Start sign-in again." }),
                ));
            };
            let Some(code) = non_empty_str(body.get("code")) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Paste the code Google showed." }),
                ));
            };
            let run_opt = state.agy_logins.lock().await.remove(&ticket);
            let Some(mut run) = run_opt else {
                return Ok((
                    StatusCode::GONE,
                    json!({ "error": "This sign-in expired. Start sign-in again." }),
                ));
            };

            if let Some(mut stdin) = run.stdin.take() {
                let line = format!("{}\n", code.trim());
                let _ = stdin.write_all(line.as_bytes()).await;
                let _ = stdin.flush().await;
            }

            let token_path = run
                .home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("antigravity-oauth-token");

            let deadline = Instant::now() + Duration::from_secs(60);
            let mut token_raw: Option<String> = None;
            while Instant::now() < deadline {
                if let Ok(text) = tokio::fs::read_to_string(&token_path).await
                    && !text.trim().is_empty()
                {
                    token_raw = Some(text);
                    break;
                }
                if let Ok(Some(_)) = run.child.try_wait() {
                    if let Ok(text) = tokio::fs::read_to_string(&token_path).await
                        && !text.trim().is_empty()
                    {
                        token_raw = Some(text);
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }

            cleanup_agy_run(run).await;

            let Some(raw) = token_raw else {
                return Ok((
                    StatusCode::OK,
                    json!({
                        "connected": false,
                        "restart": true,
                    }),
                ));
            };

            let oauth: Value = serde_json::from_str(&raw).map_err(|_| {
                "Antigravity wrote an unreadable token file. Start sign-in again.".to_owned()
            })?;
            let email = oauth
                .get("id_token_email")
                .or_else(|| oauth.get("email"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let catalog = probe_antigravity_catalog(&oauth).await;
            let payload = json!({
                "oauth": oauth,
                "email": email,
                "catalog": catalog,
            });
            store
                .set_login("antigravity", &payload.to_string())
                .await
                .map_err(|e| e.to_string())?;

            // Also push the fresh token + catalog into any already-running Cloud LXD sandboxes
            if let Ok(sandboxes) = store.list_sandboxes().await {
                for sbx in sandboxes {
                    if sbx.desired_state == DesiredSandboxState::Running
                        && safe_status(state, &sbx.sandbox_name).await == SandboxState::Running
                    {
                        inject_saved_logins(state, &sbx.sandbox_name).await;
                    }
                }
            }

            Ok((
                StatusCode::OK,
                json!({
                    "connected": true,
                    "email": email,
                    "catalog": catalog,
                    "restart": false,
                }),
            ))
        }
        "sync" => {
            let Some(oauth) = body.get("oauth") else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing oauth payload." })));
            };
            let catalog = body.get("catalog").and_then(Value::as_str);
            let email = oauth
                .get("id_token_email")
                .or_else(|| oauth.get("email"))
                .and_then(Value::as_str);
            let payload = json!({ "oauth": oauth, "catalog": catalog, "email": email });
            store
                .set_login("antigravity", &payload.to_string())
                .await
                .map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({
                    "connected": true,
                    "email": email,
                    "catalog": catalog,
                    "restart": false,
                }),
            ))
        }
        "key" => {
            let Some(api_key) = non_empty_str(body.get("apiKey")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing apiKey." })));
            };
            let payload = json!({ "apiKey": api_key });
            store
                .set_login("antigravity", &payload.to_string())
                .await
                .map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({
                    "connected": true,
                    "email": Value::Null,
                    "catalog": Value::Null,
                }),
            ))
        }
        "cancel" => {
            if let Some(ticket) = non_empty_str(body.get("ticket"))
                && let Some(run) = state.agy_logins.lock().await.remove(&ticket)
            {
                tokio::spawn(cleanup_agy_run(run));
            }
            Ok((StatusCode::OK, json!({ "cancelled": true })))
        }
        "disconnect" => {
            let _ = store.delete_login("antigravity").await;
            Ok((
                StatusCode::OK,
                json!({ "connected": false, "catalog": Value::Null }),
            ))
        }
        _ => Ok((
            StatusCode::OK,
            json!({
                "connected": false,
                "email": Value::Null,
                "catalog": Value::Null,
            }),
        )),
    }
}

async fn handle_logins(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("save");
    match action {
        "status" => {
            let logins = store.list_logins().await.map_err(|e| e.to_string())?;
            let mut result = Map::new();
            for &name in LOGIN_NAMES {
                let present = matches!(
                    logins.get(name),
                    Some(v) if !v.is_null() && v.as_str() != Some("")
                );
                result.insert(name.to_owned(), json!(present));
            }
            Ok((StatusCode::OK, Value::Object(result)))
        }
        "get" => {
            let Some(name) = non_empty_str(body.get("name")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing login name." })));
            };
            let logins = store.list_logins().await.map_err(|e| e.to_string())?;
            let val = logins.get(&name).and_then(Value::as_str);
            Ok((StatusCode::OK, json!({ "value": val })))
        }
        "remove" => {
            let Some(name) = non_empty_str(body.get("name")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing login name." })));
            };
            store.delete_login(&name).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        "github" => {
            let logins = store.list_logins().await.map_err(|e| e.to_string())?;
            let Some(raw) = logins.get("github") else {
                return Ok((StatusCode::OK, json!({ "account": null })));
            };
            let Some(mut parsed) = parse_github_login(raw) else {
                return Ok((StatusCode::OK, json!({ "account": null })));
            };
            if parsed.login.is_none()
                && let Some((login, gh_name, avatar_url, missing_wf)) =
                    fetch_github_profile(&state.http, &parsed.token).await
            {
                parsed.login = Some(login.clone());
                if parsed.name.is_none() {
                    parsed.name = gh_name.clone();
                }
                parsed.avatar_url = avatar_url.clone();
                parsed.missing_workflow_scope = Some(missing_wf);
                let enriched = json!({
                    "token": parsed.token,
                    "name": parsed.name,
                    "email": parsed.email,
                    "login": login,
                    "avatarUrl": avatar_url,
                    "missingWorkflowScope": missing_wf,
                });
                let _ = store.set_login("github", &enriched.to_string()).await;
            }
            let Some(login) = parsed.login else {
                return Ok((StatusCode::OK, json!({ "account": null })));
            };
            Ok((
                StatusCode::OK,
                json!({
                    "account": {
                        "login": login,
                        "name": parsed.name,
                        "avatarUrl": parsed.avatar_url,
                        "missingWorkflowScope": parsed.missing_workflow_scope.unwrap_or(false),
                    }
                }),
            ))
        }
        "deepapi" => Ok((StatusCode::OK, json!({ "key": null, "enabled": false }))),
        "deepapi-consent" => Ok((StatusCode::OK, json!({ "ok": true, "approved": false }))),
        _ => {
            let Some(name) = non_empty_str(body.get("name")) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing login name or value." }),
                ));
            };
            let Some(val) = body.get("value") else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing login name or value." }),
                ));
            };
            if name == "github"
                && let Some(mut parsed) = parse_github_login(val)
            {
                if let Some((login, gh_name, avatar_url, missing_wf)) =
                    fetch_github_profile(&state.http, &parsed.token).await
                {
                    parsed.login = Some(login);
                    if parsed.name.is_none() {
                        parsed.name = gh_name;
                    }
                    parsed.avatar_url = avatar_url;
                    parsed.missing_workflow_scope = Some(missing_wf);
                }
                let enriched = json!({
                    "token": parsed.token,
                    "name": parsed.name,
                    "email": parsed.email,
                    "login": parsed.login,
                    "avatarUrl": parsed.avatar_url,
                    "missingWorkflowScope": parsed.missing_workflow_scope.unwrap_or(false),
                });
                store
                    .set_login("github", &enriched.to_string())
                    .await
                    .map_err(|e| e.to_string())?;
                if let Ok(sandboxes) = store.list_sandboxes().await {
                    for sbx in sandboxes {
                        if sbx.desired_state == DesiredSandboxState::Running
                            && safe_status(state, &sbx.sandbox_name).await == SandboxState::Running
                        {
                            inject_saved_logins(state, &sbx.sandbox_name).await;
                        }
                    }
                }
                return Ok((StatusCode::OK, json!({ "ok": true })));
            }
            let encoded = serde_json::to_string(val).map_err(|e| e.to_string())?;
            store.set_login(&name, &encoded).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
    }
}

async fn build_environment_response(store: &dyn StateStore) -> Result<Map<String, Value>, StoreError> {
    let settings = get_settings(store).await?;
    let env_vars = store.list_env_secrets().await?;
    let variables: Vec<Value> = env_vars
        .into_iter()
        .map(|(name, value)| json!({ "name": name, "hint": hint_for_value(&value) }))
        .collect();
    let mut mcp_keys: Vec<String> = settings
        .get("envMcp")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    mcp_keys.sort();
    let repo_sync = settings
        .get("envRepoSync")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let repos = settings
        .get("envRepos")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut obj = Map::new();
    obj.insert("variables".to_owned(), Value::Array(variables));
    obj.insert(
        "setup".to_owned(),
        json!(settings.get("envSetup").and_then(Value::as_str).unwrap_or("")),
    );
    obj.insert("repos".to_owned(), Value::Array(repos));
    obj.insert("mcp".to_owned(), json!(mcp_keys));
    obj.insert("repoSync".to_owned(), Value::Array(repo_sync));
    obj.insert(
        "commitEmail".to_owned(),
        json!(settings.get("envCommitEmail").and_then(Value::as_str).unwrap_or("")),
    );
    obj.insert("commitSigning".to_owned(), json!({ "enabled": false }));
    obj.insert("envId".to_owned(), Value::Null);
    obj.insert("envName".to_owned(), json!("Default"));
    obj.insert("githubAccountId".to_owned(), Value::Null);
    obj.insert("matchOrgs".to_owned(), json!([]));
    obj.insert("matchRepos".to_owned(), json!([]));
    obj.insert("inheritSkills".to_owned(), json!(true));
    obj.insert("skills".to_owned(), json!([]));
    obj.insert("environments".to_owned(), json!([]));
    let github_accounts: Vec<Value> = store
        .list_logins()
        .await
        .ok()
        .and_then(|l| l.get("github").and_then(parse_github_login))
        .and_then(|p| {
            let login = p.login?;
            Some(vec![json!({
                "id": "default",
                "login": login,
                "name": p.name,
                "avatarUrl": p.avatar_url,
                "missingWorkflowScope": p.missing_workflow_scope.unwrap_or(false),
                "isDefault": true,
            })])
        })
        .unwrap_or_default();
    obj.insert("githubAccounts".to_owned(), Value::Array(github_accounts));
    Ok(obj)
}

async fn handle_environment(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    match action {
        "set" => {
            if let Some(vars) = body.get("variables").and_then(Value::as_object) {
                for (k, v) in vars {
                    if let Some(s) = v.as_str() {
                        store
                            .set_env_secret(k, s)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
                }
            }
        }
        "remove" => {
            if let Some(name) = non_empty_str(body.get("name")) {
                store
                    .delete_env_secret(&name)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        "setup" => {
            let mut patch = Map::new();
            patch.insert(
                "envSetup".to_owned(),
                json!(body.get("setup").and_then(Value::as_str).unwrap_or("")),
            );
            patch_settings(store, patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "commitEmail" => {
            let mut patch = Map::new();
            patch.insert(
                "envCommitEmail".to_owned(),
                json!(body.get("email").and_then(Value::as_str).unwrap_or("")),
            );
            patch_settings(store, patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "addRepo" => {
            if let Some(repo) = body
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let settings = get_settings(store).await.map_err(|e| e.to_string())?;
                let mut repos: BTreeSet<String> = settings
                    .get("envRepos")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                repos.insert(repo.to_owned());
                let mut patch = Map::new();
                patch.insert("envRepos".to_owned(), json!(repos.into_iter().collect::<Vec<_>>()));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        "removeRepo" => {
            if let Some(repo) = body
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let settings = get_settings(store).await.map_err(|e| e.to_string())?;
                let repos: Vec<String> = settings
                    .get("envRepos")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|r| *r != repo)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut patch = Map::new();
                patch.insert("envRepos".to_owned(), json!(repos));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        "mcp" => {
            let settings = get_settings(store).await.map_err(|e| e.to_string())?;
            let mut current = settings
                .get("envMcp")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(servers) = body.get("servers").and_then(Value::as_object) {
                for (k, v) in servers {
                    current.insert(k.clone(), v.clone());
                }
            }
            if let Some(remove) = body.get("remove").and_then(Value::as_array) {
                for k in remove.iter().filter_map(Value::as_str) {
                    current.remove(k);
                }
            }
            let mut patch = Map::new();
            patch.insert("envMcp".to_owned(), Value::Object(current));
            patch_settings(store, patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "repoSync" => {
            if let Some(repo) = body
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let settings = get_settings(store).await.map_err(|e| e.to_string())?;
                let mut list: Vec<Value> = settings
                    .get("envRepoSync")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let idx = list
                    .iter()
                    .position(|item| item.get("repo").and_then(Value::as_str) == Some(repo));
                if body.get("remove").and_then(Value::as_bool) == Some(true) {
                    if let Some(i) = idx {
                        list.remove(i);
                    }
                } else {
                    let mut entry = idx
                        .and_then(|i| list[i].as_object().cloned())
                        .unwrap_or_else(|| {
                            let mut m = Map::new();
                            m.insert("repo".to_owned(), json!(repo));
                            m.insert("branch".to_owned(), json!("main"));
                            m.insert("every".to_owned(), json!(60));
                            m.insert("on".to_owned(), json!(true));
                            m
                        });
                    if let Some(on) = body.get("on").and_then(Value::as_bool) {
                        entry.insert("on".to_owned(), json!(on));
                    }
                    if let Some(branch) = non_empty_str(body.get("branch")) {
                        entry.insert("branch".to_owned(), json!(branch));
                    }
                    if let Some(every) = body.get("every").and_then(Value::as_f64) {
                        entry.insert("every".to_owned(), json!(every));
                    }
                    if let Some(i) = idx {
                        list[i] = Value::Object(entry);
                    } else {
                        list.push(Value::Object(entry));
                    }
                }
                let mut patch = Map::new();
                patch.insert("envRepoSync".to_owned(), Value::Array(list));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        "githubBranches" => {
            let repo = non_empty_str(body.get("repo")).unwrap_or_default();
            if !is_valid_github_repo(&repo) {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("Invalid GitHub repository: {repo}") }),
                ));
            }
            let gh_token = store
                .list_logins()
                .await
                .ok()
                .and_then(|m| m.get("github").and_then(parse_github_login))
                .map(|g| g.token);
            let mut req = state
                .http
                .get(format!(
                    "https://api.github.com/repos/{repo}/branches?per_page=100"
                ))
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "cloudroom-selfhost")
                .timeout(Duration::from_secs(10));
            if let Some(tok) = gh_token.as_deref() {
                req = req.header("Authorization", format!("Bearer {tok}"));
            }
            let response = req.send().await.map_err(|e| e.to_string())?;
            if response.status() == reqwest::StatusCode::NOT_FOUND
                || response.status() == reqwest::StatusCode::UNAUTHORIZED
                || response.status() == reqwest::StatusCode::FORBIDDEN
            {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": format!("Couldn't find {repo} on GitHub.") }),
                ));
            }
            let mut branches = Vec::new();
            if response.status().is_success()
                && let Ok(Value::Array(items)) = response.json::<Value>().await
            {
                for item in items {
                    if let Some(name) = item.get("name").and_then(Value::as_str) {
                        branches.push(Value::String(name.to_owned()));
                    }
                }
            }
            let mut resp = build_environment_response(store)
                .await
                .map_err(|e| e.to_string())?;
            resp.insert("branches".to_owned(), Value::Array(branches));
            return Ok((StatusCode::OK, Value::Object(resp)));
        }
        "githubRepos" => {
            let mut resp = build_environment_response(store)
                .await
                .map_err(|e| e.to_string())?;
            let mut available = Vec::new();
            let mut ids = Map::new();
            let mut pushed = Map::new();
            if let Some(parsed) = store
                .list_logins()
                .await
                .ok()
                .and_then(|m| m.get("github").and_then(parse_github_login))
            {
                if let Some(login) = parsed.login.as_deref() {
                    resp.insert("login".to_owned(), json!(login));
                }
                if let Ok(response) = state
                    .http
                    .get("https://api.github.com/user/repos?sort=pushed&per_page=100")
                    .header("Accept", "application/vnd.github+json")
                    .header("User-Agent", "cloudroom-selfhost")
                    .header("Authorization", format!("Bearer {}", parsed.token))
                    .timeout(Duration::from_secs(10))
                    .send()
                    .await
                    && response.status().is_success()
                    && let Ok(Value::Array(items)) = response.json::<Value>().await
                {
                    for item in items {
                        let Some(full_name) = item.get("full_name").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        available.push(Value::String(full_name.to_owned()));
                        if let Some(id) = item.get("id").and_then(Value::as_i64) {
                            ids.insert(full_name.to_owned(), json!(id));
                        }
                        if let Some(ts) = item
                            .get("pushed_at")
                            .and_then(Value::as_str)
                            .and_then(parse_iso8601_ms)
                        {
                            pushed.insert(full_name.to_owned(), json!(ts));
                        }
                    }
                }
            }
            resp.insert("available".to_owned(), Value::Array(available));
            if !ids.is_empty() {
                resp.insert("ids".to_owned(), Value::Object(ids));
            }
            if !pushed.is_empty() {
                resp.insert("pushed".to_owned(), Value::Object(pushed));
            }
            return Ok((StatusCode::OK, Value::Object(resp)));
        }
        _ => {}
    }

    build_environment_response(store)
        .await
        .map(|obj| (StatusCode::OK, Value::Object(obj)))
        .map_err(|e| e.to_string())
}

fn format_loop_for_api(rec: &LoopRecord) -> Value {
    let payload = &rec.payload;
    let schedule = &rec.schedule;
    let origin = LoopOrigin::from_opt_str(payload.get("origin").and_then(Value::as_str));
    let kind = LoopKind::from_opt_str(payload.get("kind").and_then(Value::as_str));
    let secrets = payload.get("secrets").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
    });
    json!({
        "id": rec.id,
        "thread_id": payload.get("thread_id").and_then(Value::as_str).unwrap_or(""),
        "session_id": payload.get("session_id").and_then(Value::as_str),
        "project_id": if rec.project_id.is_empty() { None } else { Some(rec.project_id.as_str()) },
        "name": rec.name,
        "prompt": payload.get("prompt").and_then(Value::as_str).unwrap_or(""),
        "cron": schedule.get("cron").and_then(Value::as_str),
        "timezone": schedule.get("timezone").and_then(Value::as_str).unwrap_or("UTC"),
        "run_at": schedule.get("run_at").and_then(Value::as_str),
        "enabled": !rec.mode.is_paused(),
        "next_run_at": schedule.get("next_run_at").and_then(Value::as_str),
        "last_run_at": rec.last_run_at_ms.map(unix_ms_to_iso8601),
        "last_error": null,
        "failures": 0,
        "runs": payload.get("runs").and_then(Value::as_u64).unwrap_or(0),
        "origin": origin.as_str(),
        "created_at": unix_ms_to_iso8601(rec.created_at_ms),
        "updated_at": unix_ms_to_iso8601(rec.updated_at_ms),
        "kind": kind.as_str(),
        "new_thread": payload.get("new_thread").and_then(Value::as_bool).unwrap_or(false),
        "script": payload.get("script").and_then(Value::as_str),
        "secrets": secrets,
        "allow_mac": payload.get("allow_mac").and_then(Value::as_bool),
        "priority": payload.get("priority").and_then(Value::as_i64).unwrap_or(2),
        "pin_model": payload.get("pin_model").and_then(Value::as_bool).unwrap_or(false),
        "schedule": rec.schedule,
        "payload": rec.payload
    })
}

async fn handle_automations(
    store: &dyn StateStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("list");
    match action {
        "list" => {
            let thread_filter = body.get("thread").and_then(Value::as_str);
            let project_filter = body.get("project").and_then(Value::as_str);
            let loops: Vec<Value> = store
                .list_loops()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|l| {
                    if let Some(tf) = thread_filter
                        && l.payload.get("thread_id").and_then(Value::as_str) != Some(tf)
                    {
                        return false;
                    }
                    if let Some(pf) = project_filter
                        && l.project_id != pf
                    {
                        return false;
                    }
                    true
                })
                .map(|l| format_loop_for_api(&l))
                .collect();
            Ok((StatusCode::OK, json!({ "automations": loops })))
        }
        "create" => {
            let now = now_ms();
            let id = non_empty_str(body.get("id"))
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let mut schedule = body
                .get("schedule")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for key in ["cron", "timezone", "run_at", "next_run_at"] {
                if let Some(v) = body.get(key) {
                    schedule.insert(key.to_owned(), v.clone());
                }
            }
            let mut payload = body
                .get("payload")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let thread_id = body
                .get("thread")
                .or_else(|| body.get("thread_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let session_id = body
                .get("session")
                .or_else(|| body.get("session_id"))
                .and_then(Value::as_str);
            payload.insert("thread_id".to_owned(), json!(thread_id));
            payload.insert("session_id".to_owned(), json!(session_id));
            payload.insert(
                "prompt".to_owned(),
                json!(body.get("prompt").and_then(Value::as_str).unwrap_or("")),
            );
            payload.insert(
                "new_thread".to_owned(),
                json!(body.get("new_thread").and_then(Value::as_bool).unwrap_or(false)),
            );
            payload.insert(
                "script".to_owned(),
                json!(body.get("script").and_then(Value::as_str)),
            );
            payload.insert(
                "secrets".to_owned(),
                body.get("secrets")
                    .filter(|v| v.is_array())
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            payload.insert(
                "allow_mac".to_owned(),
                json!(body.get("allow_mac").and_then(Value::as_bool)),
            );
            payload.insert(
                "origin".to_owned(),
                json!(LoopOrigin::from_opt_str(body.get("origin").and_then(Value::as_str)).as_str()),
            );
            payload.insert(
                "kind".to_owned(),
                json!(LoopKind::from_opt_str(body.get("kind").and_then(Value::as_str)).as_str()),
            );
            payload.insert(
                "priority".to_owned(),
                json!(body.get("priority").and_then(Value::as_i64).unwrap_or(2)),
            );
            payload.insert(
                "pin_model".to_owned(),
                json!(body.get("pin_model").and_then(Value::as_bool).unwrap_or(false)),
            );
            payload.insert("runs".to_owned(), json!(0));

            let project_id = body
                .get("project")
                .or_else(|| body.get("project_id"))
                .and_then(Value::as_str)
                .unwrap_or("personal")
                .to_owned();
            let name = non_empty_str(body.get("name")).unwrap_or_else(|| "Loop".to_owned());
            let paused = body.get("enabled").and_then(Value::as_bool) == Some(false)
                || body.get("paused").and_then(Value::as_bool) == Some(true);
            let interval_secs = body
                .get("interval_secs")
                .and_then(Value::as_u64)
                .or_else(|| schedule.get("interval_secs").and_then(Value::as_u64));

            let mode = LoopMode::from_parts(paused, interval_secs.unwrap_or(0));

            let rec = store
                .upsert_loop(LoopRecord {
                    id,
                    project_id,
                    name,
                    schedule,
                    payload,
                    mode,
                    created_at_ms: now,
                    updated_at_ms: now,
                    last_run_at_ms: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "automation": format_loop_for_api(&rec) })))
        }
        "update" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let Some(mut existing) = store.get_loop(&id).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Loop not found." })));
            };
            if let Some(sched) = body.get("schedule").and_then(Value::as_object) {
                for (k, v) in sched {
                    existing.schedule.insert(k.clone(), v.clone());
                }
            }
            for key in ["cron", "timezone", "run_at", "next_run_at"] {
                if let Some(v) = body.get(key) {
                    existing.schedule.insert(key.to_owned(), v.clone());
                }
            }
            if let Some(pl) = body.get("payload").and_then(Value::as_object) {
                for (k, v) in pl {
                    existing.payload.insert(k.clone(), v.clone());
                }
            }
            for key in ["prompt", "script", "allow_mac", "priority", "pin_model", "computer"] {
                if let Some(v) = body.get(key) {
                    existing.payload.insert(key.to_owned(), v.clone());
                }
            }
            let next_paused = if let Some(enabled) = body.get("enabled").and_then(Value::as_bool) {
                !enabled
            } else if let Some(paused) = body.get("paused").and_then(Value::as_bool) {
                paused
            } else {
                existing.mode.is_paused()
            };
            let next_interval = body
                .get("interval_secs")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| existing.mode.interval_secs());
            existing.mode = LoopMode::from_parts(next_paused, next_interval);
            if let Some(name) = non_empty_str(body.get("name")) {
                existing.name = name;
            }
            if let Some(project) = body.get("project").and_then(Value::as_str) {
                existing.project_id = project.to_owned();
            }
            existing.updated_at_ms = now_ms();
            let updated = store.upsert_loop(existing).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "automation": format_loop_for_api(&updated) }),
            ))
        }
        "delete" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let deleted = store.delete_loop(&id).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true, "deleted": deleted })))
        }
        "run" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let Some(mut existing) = store.get_loop(&id).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Loop not found." })));
            };
            let now = now_ms();
            let prev_runs = existing
                .payload
                .get("runs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            existing.payload.insert("runs".to_owned(), json!(prev_runs + 1));
            existing.last_run_at_ms = Some(now);
            existing.updated_at_ms = now;
            let updated = store.upsert_loop(existing).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "ok": true, "automation": format_loop_for_api(&updated) }),
            ))
        }
        "archived" => {
            let thread = body.get("thread").and_then(Value::as_str).unwrap_or("");
            if !thread.is_empty() {
                let now = now_ms();
                for mut rec in store.list_loops().await.map_err(|e| e.to_string())? {
                    if rec.payload.get("thread_id").and_then(Value::as_str) == Some(thread)
                        && let LoopMode::Active(secs) = rec.mode
                    {
                        rec.mode = LoopMode::Paused(secs);
                        rec.updated_at_ms = now;
                        store.upsert_loop(rec).await.map_err(|e| e.to_string())?;
                    }
                }
            }
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        "settings" => {
            let settings = get_settings(store).await.map_err(|e| e.to_string())?;
            let mut current = settings
                .get("automationSettings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut changed = false;
            for (k, v) in body {
                if k != "action" {
                    current.insert(k.clone(), v.clone());
                    changed = true;
                }
            }
            if changed {
                let mut patch = Map::new();
                patch.insert("automationSettings".to_owned(), Value::Object(current.clone()));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, Value::Object(current)))
        }
        "runs" | "tokens" => Ok((StatusCode::OK, json!({ "runs": [] }))),
        "history" => Ok((StatusCode::OK, json!({ "history": [] }))),
        "events" => Ok((StatusCode::OK, json!({ "events": [] }))),
        "reports" => Ok((StatusCode::OK, json!({ "reports": [] }))),
        "averages" => Ok((StatusCode::OK, json!({ "averages": [] }))),
        "loop_keys" => Ok((StatusCode::OK, json!({ "keys": [] }))),
        "experimental_agents" => Ok((StatusCode::OK, json!({ "agents": [] }))),
        "ack" | "hook" | "unhook" | "env" | "report" => {
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        _ => Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Unknown automations action: {action}") }),
        )),
    }
}

async fn handle_thread_access(
    store: &dyn StateStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = get_settings(store).await.map_err(|e| e.to_string())?;
    let current = settings
        .get("threadAccessLevel")
        .and_then(Value::as_str)
        .and_then(|s| ThreadAccessLevel::parse(s).ok())
        .unwrap_or(ThreadAccessLevel::Full);
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    if action == "get" {
        return Ok((StatusCode::OK, json!({ "level": current.as_str() })));
    }
    let raw_requested = body.get("level").and_then(Value::as_str).unwrap_or("");
    let Ok(requested) = ThreadAccessLevel::parse(raw_requested) else {
        return Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid thread access level." }),
        ));
    };
    let next = if action == "lower" {
        current.lower_to(requested)
    } else {
        requested
    };
    let mut patch = Map::new();
    patch.insert("threadAccessLevel".to_owned(), json!(next.as_str()));
    patch_settings(store, patch)
        .await
        .map_err(|e| e.to_string())?;
    Ok((StatusCode::OK, json!({ "level": next.as_str() })))
}

async fn handle_auto_delete(
    store: &dyn StateStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = get_settings(store).await.map_err(|e| e.to_string())?;
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    if action == "deleted" {
        return Ok((StatusCode::OK, json!({ "threads": [] })));
    }
    if action == "set" {
        let days_val = body.get("days").unwrap_or(&Value::Null);
        let Ok(policy) = AutoDeletePolicy::from_json(days_val) else {
            return Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid auto-delete days value." }),
            ));
        };
        let encoded = policy.to_json();
        let mut patch = Map::new();
        patch.insert("autoDeleteDays".to_owned(), encoded.clone());
        patch_settings(store, patch)
            .await
            .map_err(|e| e.to_string())?;
        return Ok((
            StatusCode::OK,
            json!({ "days": encoded, "kept": null, "plan": null, "upgrade": null }),
        ));
    }
    let policy = settings
        .get("autoDeleteDays")
        .and_then(|v| AutoDeletePolicy::from_json(v).ok())
        .unwrap_or(AutoDeletePolicy::Never);
    Ok((
        StatusCode::OK,
        json!({ "days": policy.to_json(), "kept": null, "plan": null, "upgrade": null }),
    ))
}

async fn read_json_object(body: Body) -> Result<Map<String, Value>, (StatusCode, String)> {
    let bytes = to_bytes(body, MAX_DESKTOP_BODY_BYTES)
        .await
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.".to_owned()))?;
    if bytes.is_empty() {
        return Ok(Map::new());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid JSON body.".to_owned()))?
        .trim();
    if text.is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid JSON body.".to_owned()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err((
            StatusCode::BAD_REQUEST,
            "Expected a JSON object body.".to_owned(),
        )),
    }
}

pub async fn handle_desktop_route(
    State(state): State<Arc<AppState>>,
    Path(raw_route): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let route = raw_route.trim_end_matches('/');

    // Local bootstrap endpoints (no desktop token required yet).
    if (route == "handoff" && (method == Method::GET || method == Method::POST))
        || (route == "redeem" && method == Method::POST)
    {
        if !verify_bootstrap_auth(&headers, &state.config) {
            return json_response(
                StatusCode::UNAUTHORIZED,
                json!({ "error": "Bootstrap token required.", "code": "bootstrap_unauthorized" }),
            );
        }
        return json_response(StatusCode::OK, build_handoff_response(&state.config));
    }

    let Some(_principal) = authenticate_desktop(&headers, &state.config) else {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Unauthorized.", "code": "desktop_signed_out" }),
        );
    };

    if route == "sign-out" {
        return json_response(StatusCode::OK, json!({ "ok": true }));
    }

    if route == "connect" {
        return json_response(
            StatusCode::OK,
            json!({ "ok": true, "connected": true, "url": state.config.website_url }),
        );
    }

    if SAAS_STUB_PATHS.contains(&route) {
        return json_response(StatusCode::OK, json!({}));
    }

    let payload = if matches!(method, Method::POST | Method::PUT | Method::PATCH) {
        match read_json_object(body).await {
            Ok(map) => map,
            Err((status, msg)) => return json_response(status, json!({ "error": msg })),
        }
    } else {
        Map::new()
    };

    let result = match route {
        "sandboxes" => handle_sandboxes(&state, &payload).await,
        "vps" => handle_vps(&state, &payload)
            .await
            .map(|v| (StatusCode::OK, v)),
        "codex-accounts" => handle_codex_accounts(state.store.as_ref(), &payload).await,
        "antigravity" => handle_antigravity(&state, &payload).await,
        "logins" => handle_logins(&state, &payload).await,
        "environment" => handle_environment(&state, &payload).await,
        "automations" => handle_automations(state.store.as_ref(), &payload).await,
        "thread-access" => handle_thread_access(state.store.as_ref(), &payload).await,
        "auto-delete" => handle_auto_delete(state.store.as_ref(), &payload).await,
        "usage" => Ok((StatusCode::OK, unlimited_usage_response())),
        _ => Ok((
            StatusCode::NOT_FOUND,
            json!({ "error": format!("Unknown desktop route: {route}") }),
        )),
    };

    match result {
        Ok((status, body)) => json_response(status, body),
        Err(err) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err })),
    }
}
