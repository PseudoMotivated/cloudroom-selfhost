use super::non_empty_str;
use super::sandboxes::safe_status;
use crate::AppState;
use cloudroom_lxc_driver::{ExecOptions, SandboxState};
use cloudroom_selfhost_protocol::DesiredSandboxState;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::time::Duration;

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

pub(super) struct ParsedGithubLogin {
    pub(super) token: String,
    pub(super) name: Option<String>,
    email: Option<String>,
    pub(super) login: Option<String>,
    pub(super) avatar_url: Option<String>,
    pub(super) missing_workflow_scope: Option<bool>,
}

pub(super) fn parse_github_login(val: &Value) -> Option<ParsedGithubLogin> {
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

pub(super) async fn inject_saved_logins(state: &AppState, sandbox_name: &str) {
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
                   .hermes .kimi-code .kimi-code/credentials .agent-zero .openclaw \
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
            "openclaw" => {
                files.extend(openclaw_login_files(payload, &val));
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
                    "chown -R cloudroom-agent:cloudroom-agent /home/cloudroom-agent/.codex /home/cloudroom-agent/.claude /home/cloudroom-agent/.gemini /home/cloudroom-agent/.local/share/opencode /home/cloudroom-agent/.pi /home/cloudroom-agent/.config /home/cloudroom-agent/.gitconfig /home/cloudroom-agent/.local/share/devin /home/cloudroom-agent/.hermes/auth.json /home/cloudroom-agent/.hermes/.env /home/cloudroom-agent/.hermes/config.yaml /home/cloudroom-agent/.kimi-code /home/cloudroom-agent/.agent-zero /home/cloudroom-agent/.openclaw /home/cloudroom-agent/.a0lite/config /home/cloudroom-agent/.omp/agent 2>/dev/null || true; chown cloudroom:cloudroom /var/lib/cloudroom/history/claude-oauth-token /var/lib/cloudroom/history/claude-api-key 2>/dev/null || true".to_owned(),
                ],
                ExecOptions::default(),
            )
            .await;
    }
}

fn openclaw_login_files(payload: &Value, raw: &Value) -> Vec<(String, String, &'static str)> {
    let mut files = Vec::new();
    let mut add = |path: &str, content: String| {
        if !content.trim().is_empty() {
            files.push((
                format!("/home/cloudroom-agent/.openclaw/{path}"),
                content,
                "0600",
            ));
        }
    };
    if let Some(text) = payload.as_str() {
        let trimmed = text.trim();
        if let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            && parsed.is_object()
        {
            return openclaw_login_files(&parsed, raw);
        }
        add("openclaw.json", text.to_owned());
        return files;
    }
    if let Some(obj) = payload.as_object() {
        let mut wrote = false;
        for (field, path) in [
            ("openclaw", "openclaw.json"),
            ("config", "openclaw.json"),
            ("openclaw.json", "openclaw.json"),
            ("auth", "auth.json"),
            ("auth.json", "auth.json"),
            ("env", ".env"),
            (".env", ".env"),
        ] {
            if let Some(value) = obj.get(field) {
                let content = match value {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(_) | Value::Array(_) => serde_json::to_string(value).ok(),
                    _ => None,
                };
                if let Some(content) = content {
                    add(path, content);
                    wrote = true;
                }
            }
        }
        if !wrote && let Ok(content) = serde_json::to_string(payload) {
            add("openclaw.json", content);
        }
        return files;
    }
    if let Some(text) = raw.as_str() {
        add("openclaw.json", text.to_owned());
    }
    files
}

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

pub(super) async fn handle_logins(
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
