mod access;
mod codex;
mod login;
mod policy;

pub use access::*;
pub use codex::*;
pub use login::*;
pub use policy::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    Claude,
    Codex,
    Pi,
    Github,
    Cursor,
    Opencode,
    Mcp,
    Hermes,
    Devin,
    Kimi,
    Antigravity,
    Openclaw,
    AgentZero,
    Omp,
    A0lite,
}

impl Provider {
    pub const ALL: [Self; 15] = [
        Self::Claude,
        Self::Codex,
        Self::Pi,
        Self::Github,
        Self::Cursor,
        Self::Opencode,
        Self::Mcp,
        Self::Hermes,
        Self::Devin,
        Self::Kimi,
        Self::Antigravity,
        Self::Openclaw,
        Self::AgentZero,
        Self::Omp,
        Self::A0lite,
    ];

    pub fn parse(name: &str) -> Result<Self, String> {
        serde_json::from_value(Value::String(name.into())).map_err(|_| "Unknown provider".into())
    }

    pub fn name(self) -> String {
        serde_json::to_value(self).unwrap().as_str().unwrap().into()
    }
}

pub enum Claude<'a> {
    Setup { token: &'a str, plan: &'a str },
    Key(&'a str),
    Native(&'a Value),
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains(['\n', '\r', '\0']))
        .ok_or_else(|| format!("Invalid credential field {key}"))
}

impl<'a> Claude<'a> {
    pub fn parse(value: &'a Value) -> Result<Self, String> {
        match (
            value.get("token"),
            value.get("apiKey"),
            value.get("claudeAiOauth"),
        ) {
            (Some(_), None, None) => Ok(Self::Setup {
                token: field(value, "token")?,
                plan: if value["plan"].is_null() {
                    ""
                } else {
                    field(value, "plan")?
                },
            }),
            (None, Some(_), None) => Ok(Self::Key(field(value, "apiKey")?)),
            (None, None, Some(oauth)) => {
                field(oauth, "accessToken")?;
                Ok(Self::Native(oauth))
            }
            _ => Err("Invalid or ambiguous Claude credentials".into()),
        }
    }
}

pub enum Cursor<'a> {
    Key(&'a str),
    OAuth(&'a Value),
}

impl<'a> Cursor<'a> {
    pub fn parse(value: &'a Value) -> Result<Self, String> {
        match (value.get("apiKey"), value.get("accessToken")) {
            (Some(_), None) => Ok(Self::Key(field(value, "apiKey")?)),
            (None, Some(_)) => {
                field(value, "accessToken")?;
                Ok(Self::OAuth(value))
            }
            _ => Err("Invalid or ambiguous Cursor credentials".into()),
        }
    }
}

pub enum Antigravity<'a> {
    Key(&'a str),
    OAuth {
        login: &'a Value,
        grant: &'a str,
        expiry: Option<i64>,
    },
}

impl<'a> Antigravity<'a> {
    pub fn parse(value: &'a Value) -> Result<Self, String> {
        match (value.get("apiKey"), value.get("oauth")) {
            (Some(_), None) => {
                let key = field(value, "apiKey")?;
                if key.len() > 4096 || !key.bytes().all(|c| c.is_ascii_graphic()) {
                    return Err("Invalid Antigravity key".into());
                }
                Ok(Self::Key(key))
            }
            (None, Some(login)) => Self::parse_oauth(login),
            _ => Err("Invalid or ambiguous Antigravity credentials".into()),
        }
    }

    pub fn parse_oauth(login: &'a Value) -> Result<Self, String> {
        let token = login
            .get("token")
            .ok_or("Invalid Antigravity OAuth credentials")?;
        field(token, "access_token")?;
        let grant = field(token, "refresh_token")?;
        let expiry = token["expiry"]
            .as_str()
            .map(crate::parse_iso8601_unix_secs)
            .transpose()
            .map_err(|_| "Invalid Antigravity expiry")?;
        Ok(Self::OAuth {
            login,
            grant,
            expiry,
        })
    }

    pub fn due(&self, now_ms: i64) -> bool {
        matches!(self, Self::OAuth { expiry, .. } if expiry.is_none_or(|t| t <= now_ms / 1000 + 120))
    }

    pub fn supersedes(&self, incoming: &Self) -> bool {
        matches!(
            (self, incoming),
            (
                Self::OAuth {
                    grant: a,
                    expiry: x,
                    ..
                },
                Self::OAuth {
                    grant: b,
                    expiry: y,
                    ..
                }
            ) if a == b && x > y
        )
    }
}

pub enum Ticket<T> {
    Pending(T),
    Expired(T),
    Gone,
}

impl<T> Ticket<T> {
    pub fn claim(value: Option<T>, expired: impl FnOnce(&T) -> bool) -> Self {
        match value {
            None => Self::Gone,
            Some(v) if expired(&v) => Self::Expired(v),
            Some(v) => Self::Pending(v),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Stamp {
    Absent,
    Installed {
        digest: String,
        identity: Option<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Preserve,
    Remove,
    Replace,
    Renew,
}

impl Stamp {
    pub fn reconcile(&self, previous: Option<&Self>) -> Change {
        match (previous, self) {
            (Some(old), new) if old == new => Change::Preserve,
            (_, Self::Absent) => Change::Remove,
            (
                Some(Self::Installed {
                    identity: Some(old),
                    ..
                }),
                Self::Installed {
                    identity: Some(new),
                    ..
                },
            ) if old == new => Change::Renew,
            _ => Change::Replace,
        }
    }
}
