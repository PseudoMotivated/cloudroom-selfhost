mod catalog;
mod session;

pub(crate) use session::AgyLoginRun;
pub(super) use session::cancel_all;

use crate::AppState;
use cloudroom_host_state::now_ms;
use cloudroom_selfhost_protocol::credentials::{Antigravity, Provider};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::fs;
use tokio::process::Command;

const AGY: &str = "/usr/local/bin/agy";

fn parse_login(raw: &str) -> Result<Value, String> {
    let login = serde_json::Deserializer::from_str(raw)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
        .ok_or("Unreadable Antigravity login")?;
    Antigravity::parse_oauth(&login)?;
    Ok(login)
}

pub(super) async fn saved(state: &AppState) -> Result<Option<Value>, String> {
    Ok(state
        .store
        .list_logins()
        .await
        .map_err(|e| e.to_string())?
        .remove("antigravity"))
}

pub(super) fn identity(value: &Value) -> Result<String, String> {
    match Antigravity::parse(value)? {
        Antigravity::Key(key) => Ok(json!(["key", key]).to_string()),
        Antigravity::OAuth { grant, .. } => Ok(json!(["oauth", grant]).to_string()),
    }
}

async fn probe(oauth: &Value) -> Result<Value, String> {
    let home = std::env::temp_dir().join(format!("cloudroom-agy-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&home)
        .await
        .map_err(|e| e.to_string())?;
    let result = async {
        let dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&dir).await.map_err(|e| e.to_string())?;
        let path = dir.join("antigravity-oauth-token");
        fs::write(&path, oauth.to_string())
            .await
            .map_err(|e| e.to_string())?;
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            Command::new(AGY)
                .arg("models")
                .env("HOME", &home)
                .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| "Antigravity probe timed out")?
        .map_err(|e| format!("Cannot run agy: {e}"))?;
        let catalog = catalog::parse(&String::from_utf8_lossy(&output.stdout));
        if !output.status.success() || catalog.is_none() {
            return Err("Antigravity model catalog unavailable".into());
        }
        let updated = parse_login(&fs::read_to_string(&path).await.map_err(|e| e.to_string())?)?;
        Ok(json!({ "oauth": updated, "catalog": catalog }))
    }
    .await;
    fs::remove_dir_all(&home).await.map_err(|e| e.to_string())?;
    result
}

fn status(value: Option<&Value>) -> Result<Value, String> {
    let Some(value) = value else {
        return Ok(json!({
            "connected": false,
            "catalog": null,
            "email": null,
            "refreshDue": false
        }));
    };
    let login = Antigravity::parse(value)?;
    let email = match login {
        Antigravity::Key(_) => None,
        Antigravity::OAuth { login, .. } => {
            login.get("id_token_email").or_else(|| login.get("email"))
        }
    };
    let has_catalog = value["catalog"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty());
    Ok(json!({
        "connected": true,
        "email": email,
        "catalog": value["catalog"],
        "restart": false,
        "refreshDue": login.due(now_ms()) || (matches!(login, Antigravity::OAuth { .. }) && !has_catalog)
    }))
}

async fn sync(
    state: &AppState,
    mut value: Value,
    force: bool,
    writer: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<(StatusCode, Value), String> {
    if let Err(error) = Antigravity::parse(&value) {
        return Ok((StatusCode::BAD_REQUEST, json!({ "error": error })));
    }
    if let Some(old) = saved(state).await?
        && Antigravity::parse(&old)?.supersedes(&Antigravity::parse(&value)?)
    {
        value = old;
    }
    if let Antigravity::OAuth { login, .. } = Antigravity::parse(&value)?
        && (force || status(Some(&value))?["refreshDue"] == true)
    {
        value = probe(login).await?;
    }
    super::save(state, Provider::Antigravity, &value, writer).await?;
    Ok((StatusCode::OK, status(saved(state).await?.as_ref())?))
}

pub(super) async fn refresh_due(state: &AppState) -> Result<bool, String> {
    if let Some(value) = saved(state).await?
        && status(Some(&value))?["refreshDue"] == true
        && let Antigravity::OAuth { login, .. } = Antigravity::parse(&value)?
    {
        let next = probe(login).await?;
        state
            .store
            .set_login("antigravity", &next.to_string())
            .await
            .map_err(|_| "Failed to persist Antigravity renewal")?;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) async fn handle_antigravity(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    if matches!(action, "begin" | "complete" | "cancel") {
        return session::handle(state, body).await;
    }
    let writer = state.authority.lock().await;
    let result = match action {
        "status" => status(saved(state).await?.as_ref())?,
        "refresh" => match saved(state).await? {
            Some(value) => return sync(state, value, true, &writer).await,
            None => status(None)?,
        },
        "key" => {
            return sync(state, json!({ "apiKey": body.get("apiKey") }), false, &writer).await;
        }
        "sync" => {
            return sync(
                state,
                json!({ "oauth": body.get("oauth"), "catalog": body.get("catalog") }),
                false,
                &writer,
            )
            .await;
        }
        "disconnect" => {
            super::remove(state, Provider::Antigravity, &writer).await?;
            status(None)?
        }
        _ => {
            return Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": "Unknown Antigravity action" }),
            ));
        }
    };
    Ok((StatusCode::OK, result))
}
