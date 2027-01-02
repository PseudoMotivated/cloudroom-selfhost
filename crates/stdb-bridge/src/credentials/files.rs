use super::github::{format_gh_hosts_yaml, format_git_config, parse_github_login};
use cloudroom_host_state::sha256_hex;
use cloudroom_selfhost_protocol::credentials::{
    Antigravity as Agy, Claude as ClaudeLogin, Codex as CodexLogin, Cursor as CursorLogin, Provider,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Default, Serialize)]
pub(super) struct Files {
    pub writes: BTreeMap<String, Option<String>>,
    pub fields: BTreeMap<String, Value>,
    pub kimi: bool,
    pub omp: Option<Value>,
}

impl Files {
    fn file(&mut self, path: &str, text: Option<String>) {
        self.writes.insert(path.into(), text);
    }

    pub fn provider(&mut self, provider: Provider, login: Option<&Value>) -> Result<(), String> {
        use Provider::*;
        let value = login.unwrap_or(&Value::Null);
        let invalid = || format!("Invalid {} credentials", provider.name());
        if login.is_some()
            && value.as_object().is_none_or(|o| o.is_empty())
            && !(provider == Opencode && value.is_array())
        {
            return Err(invalid());
        }
        match provider {
            Codex => {
                let auth = super::codex::projection(
                    login.map_or(CodexLogin::Disconnected, CodexLogin::Native),
                )?;
                self.file(".codex/auth.json", auth.map(|v| v.to_string()));
            }
            Github => {
                let gh = login
                    .map(|v| parse_github_login(v).ok_or_else(invalid))
                    .transpose()?;
                self.file(
                    ".config/gh/hosts.yml",
                    gh.as_ref().map(|g| {
                        format_gh_hosts_yaml(
                            g.login
                                .as_deref()
                                .or(g.name.as_deref())
                                .unwrap_or("github-user"),
                            &g.token,
                        )
                    }),
                );
                if let Some(g) = gh {
                    self.file(
                        ".gitconfig",
                        Some(format_git_config(g.name.as_deref(), g.email.as_deref())),
                    );
                }
            }
            Claude => {
                let (token, key, native) = match login.map(ClaudeLogin::parse).transpose()? {
                    Some(ClaudeLogin::Setup { token, plan }) => {
                        (Some(format!("{token}\n{plan}\n")), None, Value::Null)
                    }
                    Some(ClaudeLogin::Key(key)) => (None, Some(format!("{key}\n")), Value::Null),
                    Some(ClaudeLogin::Native(oauth)) => (None, None, oauth.clone()),
                    None => (None, None, Value::Null),
                };
                self.file("@claude-oauth-token", token);
                self.file("@claude-api-key", key);
                self.fields.insert("claudeAiOauth".into(), native);
            }
            Mcp => {
                let mut entries = value["mcpOAuth"].clone();
                if login.is_some() {
                    for entry in entries.as_object_mut().ok_or_else(invalid)?.values_mut() {
                        entry
                            .as_object_mut()
                            .ok_or_else(invalid)?
                            .remove("refreshToken");
                    }
                }
                self.file(
                    "@claude-mcp-signins",
                    login.map(|_| sha256_hex(entries.to_string().as_bytes())),
                );
                self.fields.insert("mcpOAuth".into(), entries);
            }
            Antigravity => {
                let (key, oauth) = match login.map(Agy::parse).transpose()? {
                    Some(Agy::Key(k)) => (Some(k.to_owned()), None),
                    Some(Agy::OAuth { login, .. }) => (None, Some(login.to_string())),
                    None => (None, None),
                };
                self.file(".gemini/antigravity-cli/cloudroom-api-key", key);
                self.file(".gemini/antigravity-cli/antigravity-oauth-token", oauth);
                self.file(
                    ".gemini/antigravity-cli/cloudroom-models",
                    value["catalog"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| format!("{}\n", s.trim_end())),
                );
                self.file(
                    ".gemini/antigravity-cli/.cloudroom-managed",
                    Some(String::new()),
                );
            }
            Cursor => {
                let (key, auth) = match login.map(CursorLogin::parse).transpose()? {
                    Some(CursorLogin::Key(k)) => (Some(k.to_owned()), None),
                    Some(CursorLogin::OAuth(v)) => (None, Some(v.to_string())),
                    None => (None, None),
                };
                self.file(".cursor/cloudroom-api-key", key);
                self.file(".config/cursor/auth.json", auth);
            }
            Pi => self.file(".pi/agent/auth.json", login.map(Value::to_string)),
            Opencode => {
                let wrapped = value["config"].is_string() || value["auth"].is_string();
                self.file(
                    ".local/share/opencode/auth.json",
                    if wrapped {
                        value["auth"].as_str().map(str::to_owned)
                    } else {
                        login.map(Value::to_string)
                    },
                );
                self.file(
                    ".config/opencode/opencode.json",
                    value["config"].as_str().map(str::to_owned),
                );
            }
            AgentZero => {
                let host = value["host"].as_str().filter(|h| {
                    !h.is_empty()
                        && !h
                            .chars()
                            .any(|c| c.is_control() || c.is_whitespace() || "'\"#\\`$".contains(c))
                });
                if login.is_some() && host.is_none() {
                    return Err(invalid());
                }
                self.file(
                    ".agent-zero/.env",
                    host.map(|h| format!("AGENT_ZERO_HOST={h}\n")),
                );
                self.file(
                    ".agent-zero/session_cookies.json",
                    host.zip(value["cookies"].as_array())
                        .map(|(h, c)| json!({ "hosts": { (h): c } }).to_string()),
                );
            }
            Openclaw => {
                let get = |fields: &[&str]| {
                    fields.iter().find_map(|k| match &value[*k] {
                        Value::String(s) => Some(s.clone()),
                        v if v.is_object() => Some(v.to_string()),
                        _ => None,
                    })
                };
                self.file(
                    ".openclaw/openclaw.json",
                    get(&["config", "openclaw", "openclaw.json"]).or_else(|| {
                        login
                            .filter(|v| v.get("models").is_some() || v.get("agents").is_some())
                            .map(Value::to_string)
                    }),
                );
                self.file(".openclaw/auth.json", get(&["auth", "auth.json"]));
                self.file(".openclaw/.env", get(&["env", ".env"]));
                self.file(
                    ".openclaw/agents/main/agent/auth-profiles.json",
                    value["profiles"]
                        .as_object()
                        .map(|p| json!({ "version": 1, "profiles": p }).to_string()),
                );
            }
            Hermes | Devin | Kimi | Omp | A0lite => {
                let fields: &[(&str, &str)] = match provider {
                    Hermes => &[
                        ("auth", ".hermes/auth.json"),
                        ("env", ".hermes/.env"),
                        ("config", ".hermes/config.yaml"),
                    ],
                    Devin => &[("credentials", ".local/share/devin/credentials.toml")],
                    Kimi => &[("config", ".kimi-code/config.toml")],
                    Omp => &[
                        ("config", ".omp/agent/config.yml"),
                        ("models", ".omp/agent/models.yml"),
                    ],
                    A0lite => &[
                        ("config", ".a0lite/config/.a0lite/config.json"),
                        ("env", ".a0lite/config/.a0lite/.env"),
                    ],
                    _ => unreachable!(),
                };
                let mut count = 0;
                for (field, path) in fields {
                    let text = value[*field].as_str().filter(|s| !s.trim().is_empty());
                    if text.is_some() {
                        count += 1;
                    }
                    self.file(path, text.map(str::to_owned));
                }
                if provider == Kimi {
                    self.kimi = true;
                    if let Some(tokens) = value["credentials"].as_object() {
                        for (name, token) in tokens {
                            if !name.ends_with(".json")
                                || name.starts_with('.')
                                || name.len() > 133
                                || !name
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                            {
                                return Err(invalid());
                            }
                            self.file(
                                &format!(".kimi-code/credentials/{name}"),
                                Some(token.as_str().ok_or_else(invalid)?.to_owned()),
                            );
                            count += 1;
                        }
                    }
                }
                if provider == Omp
                    && let Some(auth) = value["auth"].as_str()
                {
                    self.omp = Some(serde_json::from_str(auth).map_err(|_| invalid())?);
                    count += 1;
                }
                if login.is_some() && count == 0 {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }
}
