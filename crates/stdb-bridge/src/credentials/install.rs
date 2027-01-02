use super::Snapshot;
use super::files::Files;
use crate::AppState;
use crate::stdb_client::SandboxRecord;
use cloudroom_host_state::sha256_hex;
use cloudroom_lxc_driver::ExecOptions;
use cloudroom_selfhost_protocol::credentials::{
    Access, Change, Materialization, Provider, Stamp, Workload,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Manifest {
    providers: BTreeMap<Provider, Stamp>,
    environment: Option<String>,
    servers: Option<String>,
    names: Vec<String>,
    email: Option<String>,
}

pub(super) enum Target<'a> {
    Thread(&'a SandboxRecord),
    Machine { name: &'a str, access: &'a Access },
}

impl Snapshot {
    pub(super) async fn install(
        &self,
        state: &AppState,
        target: Target<'_>,
        fresh: bool,
    ) -> Result<(), String> {
        let (name, access, core) = match target {
            Target::Thread(rec) => (rec.sandbox_name.as_str(), &rec.access, Some(rec)),
            Target::Machine { name, access } => (name, access, None),
        };
        let plan = match core {
            Some(_) => Workload::Thread(access),
            None => Workload::Machine(access),
        }
        .plan();
        let providers = matches!(plan, Materialization::FullThread | Materialization::Providers);
        let key = format!("credentials.v1.{name}");
        let raw = state
            .store
            .get_config(&key)
            .await
            .map_err(|e| e.to_string())?;
        let previous: Manifest = match raw {
            Some(raw) if !fresh => {
                serde_json::from_str(&raw).map_err(|_| "Invalid credential manifest")?
            }
            _ => Manifest::default(),
        };
        let mut next = Manifest::default();
        let mut files = Files::default();
        let mut notifications = Vec::new();
        let mut reset_omp = false;
        for provider in Provider::ALL {
            let value = self.logins.get(&provider).filter(|_| providers);
            let stamp = match value {
                Some(v) => Stamp::Installed {
                    digest: sha256_hex(v.to_string().as_bytes()),
                    identity: match provider {
                        Provider::Codex => {
                            Some(sha256_hex(super::codex::identity(v).as_bytes()))
                        }
                        Provider::Antigravity => {
                            Some(sha256_hex(super::antigravity::identity(v)?.as_bytes()))
                        }
                        _ => None,
                    },
                },
                None => Stamp::Absent,
            };
            let old = previous.providers.get(&provider);
            let change = stamp.reconcile(old);
            next.providers.insert(provider, stamp);
            if change == Change::Preserve || fresh && value.is_none() {
                continue;
            }
            files.provider(provider, value)?;
            if provider == Provider::Omp {
                reset_omp = matches!(old, Some(Stamp::Installed { .. }));
            }
            if !fresh && (value.is_some() || matches!(old, Some(Stamp::Installed { .. }))) {
                let event = match (provider, change) {
                    (Provider::Codex, Change::Renew) => Some("codex/renewed"),
                    (Provider::Codex, _) => Some("codex/switched"),
                    (Provider::Claude, _) => Some("claude/switched"),
                    (Provider::Cursor, _) => Some("cursor/switched"),
                    (Provider::Antigravity, Change::Renew) => None,
                    (Provider::Antigravity, _) => Some("antigravity/switched"),
                    _ => None,
                };
                if let Some(event) = event {
                    notifications.push(event);
                }
            }
        }

        if fresh && core.is_some() {
            files.writes.insert(
                ".gemini/antigravity-cli/.cloudroom-managed".into(),
                Some(String::new()),
            );
        }
        let mut env = BTreeMap::new();
        if matches!(
            plan,
            Materialization::FullThread | Materialization::ThreadEnvironment(_)
        ) {
            for (k, v) in &self.environment {
                if access.allows(k) {
                    env.insert(k.clone(), v.clone());
                }
            }
            if providers
                && let Some(gh) = self
                    .logins
                    .get(&Provider::Github)
                    .and_then(super::parse_github_login)
            {
                let safe_tok = gh.token.replace(['\r', '\n'], "");
                if !safe_tok.is_empty() {
                    env.entry("GH_TOKEN".into()).or_insert(safe_tok);
                }
            }
            let mut text = String::new();
            for (k, v) in &env {
                cloudroom_selfhost_protocol::validate_env_key(k).map_err(|e| e.to_string())?;
                cloudroom_selfhost_protocol::validate_env_value(v)
                    .map_err(|_| "Invalid environment value")?;
                text.push_str(&format!("{k}={v}\n"));
            }
            next.environment = Some(sha256_hex(text.as_bytes()));
            if next.environment != previous.environment {
                files.writes.insert("@environment".into(), Some(text));
            }
        }
        let servers = if providers {
            self.settings
                .get("envMcp")
                .cloned()
                .unwrap_or_else(|| json!({}))
        } else {
            json!({})
        };
        next.names = servers
            .as_object()
            .ok_or("Malformed MCP servers")?
            .keys()
            .cloned()
            .collect();
        next.servers = Some(sha256_hex(servers.to_string().as_bytes()));
        let email = self
            .settings
            .get("envCommitEmail")
            .and_then(Value::as_str)
            .filter(|s| providers && !s.trim().is_empty());
        next.email = email.map(|e| sha256_hex(e.as_bytes()));
        if next == previous && !fresh {
            return Ok(());
        }
        let request = json!({
            "files": files,
            "resetOmp": reset_omp,
            "email": email,
            "setup": self.settings.get("envSetup").and_then(Value::as_str).filter(|_| fresh && core.is_some() && providers),
            "environment": env,
            "servers": (next.servers != previous.servers).then_some(servers),
            "remove": previous.names,
        });
        let result = state
            .driver
            .exec(
                name,
                vec![
                    "/usr/bin/python3".into(),
                    "-I".into(),
                    "-c".into(),
                    include_str!("install.py").into(),
                ],
                ExecOptions {
                    stdin: Some(request.to_string().into_bytes()),
                    timeout_ms: Some(120_000),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| format!("Cannot install credentials on {name}: {e}"))?;
        if result.exit_code() != Some(0) {
            return Err(format!(
                "Credential installation failed on {name} (exit {:?})",
                result.exit_code()
            ));
        }
        if !fresh && let Some(rec) = core {
            for event in notifications {
                let url = format!(
                    "http://127.0.0.1:{}/v1/accounts/{event}",
                    rec.core_port.get()
                );
                let response = state
                    .http
                    .post(url)
                    .timeout(Duration::from_secs(30))
                    .bearer_auth(&rec.core_token)
                    .send()
                    .await
                    .and_then(reqwest::Response::error_for_status)
                    .map_err(|e| format!("Core {event} on {name}: {e}"))?;
                let body = response
                    .json::<Value>()
                    .await
                    .map_err(|_| format!("Invalid Core {event} response"))?;
                if !body["continued"].is_array() {
                    return Err(format!("Missing Core {event} continuation"));
                }
            }
        }
        state
            .store
            .set_config(&key, &json!(next).to_string())
            .await
            .map_err(|e| e.to_string())
    }
}
