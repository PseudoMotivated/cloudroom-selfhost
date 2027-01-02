use crate::credentials::{
    Antigravity as AgyLogin, Claude as ClaudeLogin, Cursor as CursorLogin, Provider,
};
use serde_json::Value;

pub struct GithubLogin {
    pub token: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub login: Option<String>,
    pub avatar_url: Option<String>,
    pub missing_workflow_scope: Option<bool>,
}

impl GithubLogin {
    pub fn parse(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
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
        Some(Self {
            token,
            name: str_opt("name"),
            email: str_opt("email"),
            login: str_opt("login"),
            avatar_url: str_opt("avatarUrl"),
            missing_workflow_scope: obj.get("missingWorkflowScope").and_then(Value::as_bool),
        })
    }
}

pub fn validate_login_payload(provider: Provider, value: &Value) -> Result<(), String> {
    use Provider::*;
    let invalid = || format!("Invalid {} credentials", provider.name());
    if value.as_object().is_none_or(|o| o.is_empty()) && !(provider == Opencode && value.is_array())
    {
        return Err(invalid());
    }
    match provider {
        Codex => {
            if value["OPENAI_API_KEY"].as_str().is_none_or(str::is_empty)
                && value["tokens"]["access_token"]
                    .as_str()
                    .is_none_or(str::is_empty)
            {
                return Err("Invalid native Codex login".into());
            }
        }
        Github => {
            GithubLogin::parse(value).ok_or_else(invalid)?;
        }
        Claude => {
            ClaudeLogin::parse(value)?;
        }
        Cursor => {
            CursorLogin::parse(value)?;
        }
        Antigravity => {
            AgyLogin::parse(value)?;
        }
        Mcp => {
            let entries = value["mcpOAuth"].as_object().ok_or_else(invalid)?;
            for entry in entries.values() {
                if !entry.is_object() {
                    return Err(invalid());
                }
            }
        }
        Pi | Opencode | Openclaw => {}
        AgentZero => {
            let valid_host = value["host"].as_str().is_some_and(|h| {
                !h.is_empty()
                    && !h
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace() || "'\"#\\`$".contains(c))
            });
            if !valid_host {
                return Err(invalid());
            }
        }
        Hermes | Devin | Kimi | Omp | A0lite => {
            let fields: &[&str] = match provider {
                Hermes => &["auth", "env", "config"],
                Devin => &["credentials"],
                Kimi => &["config"],
                Omp => &["config", "models"],
                A0lite => &["config", "env"],
                _ => unreachable!(),
            };
            let mut count = fields
                .iter()
                .filter(|field| value[*field].as_str().is_some_and(|s| !s.trim().is_empty()))
                .count();
            if provider == Kimi
                && let Some(tokens) = value["credentials"].as_object()
            {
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
                    token.as_str().ok_or_else(invalid)?;
                    count += 1;
                }
            }
            if provider == Omp
                && let Some(auth) = value["auth"].as_str()
            {
                serde_json::from_str::<Value>(auth).map_err(|_| invalid())?;
                count += 1;
            }
            if count == 0 {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

pub fn parse_login_payload(provider: Provider, raw: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| format!("Invalid {} login JSON", provider.name()))?;
    validate_login_payload(provider, &value)?;
    Ok(value)
}
