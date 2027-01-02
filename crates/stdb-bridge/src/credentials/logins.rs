use super::github::{fetch_github_profile, parse_github_login};
use super::non_empty_str;
use crate::AppState;
use cloudroom_selfhost_protocol::credentials::{Codex, Provider};
use http::StatusCode;
use serde_json::{Map, Value, json};

fn parse_input(raw: &Value) -> Result<Value, String> {
    match raw.as_str() {
        Some(s) => serde_json::from_str(s).map_err(|_| "Invalid login JSON".into()),
        None => Ok(raw.clone()),
    }
}

pub(crate) async fn handle_logins(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let writer = state.authority.lock().await;
    let accounts = super::codex::load(state).await?;
    let store = state.store.as_ref();
    let action = body.get("action").and_then(Value::as_str).unwrap_or("save");
    match action {
        "status" => {
            let logins = store.list_logins().await.map_err(|e| e.to_string())?;
            let mut result = Map::new();
            for provider in Provider::ALL {
                let name = provider.name();
                let connected = if provider == Provider::Codex {
                    match accounts.source(logins.get("codex")) {
                        Codex::Managed(account) => account.is_healthy(),
                        Codex::Native(_) => true,
                        Codex::Disconnected => false,
                    }
                } else {
                    logins.contains_key(&name)
                };
                result.insert(name, json!(connected));
            }
            Ok((StatusCode::OK, Value::Object(result)))
        }
        "get" => {
            let Some(name) = non_empty_str(body.get("name")) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing login name." }),
                ));
            };
            if let Err(error) = Provider::parse(&name) {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": error })));
            }
            let logins = store.list_logins().await.map_err(|e| e.to_string())?;
            let val = logins.get(&name).map(Value::to_string);
            Ok((StatusCode::OK, json!({ "value": val })))
        }
        "remove" => {
            let Some(name) = non_empty_str(body.get("name")) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing login name." }),
                ));
            };
            let provider = match Provider::parse(&name) {
                Ok(p) => p,
                Err(error) => return Ok((StatusCode::BAD_REQUEST, json!({ "error": error }))),
            };
            super::remove(state, provider, &writer).await?;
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
                super::save(state, Provider::Github, &enriched, &writer).await?;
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
        "save" => {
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
            let provider = match Provider::parse(&name) {
                Ok(p) => p,
                Err(error) => return Ok((StatusCode::BAD_REQUEST, json!({ "error": error }))),
            };
            let payload = match parse_input(val) {
                Ok(p) => p,
                Err(error) => return Ok((StatusCode::BAD_REQUEST, json!({ "error": error }))),
            };
            if provider == Provider::Github {
                let Some(mut parsed) = parse_github_login(&payload) else {
                    return Ok((
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "Invalid github credentials" }),
                    ));
                };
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
                super::save(state, Provider::Github, &enriched, &writer).await?;
            } else {
                if provider == Provider::Codex && accounts.contains_managed(&payload) {
                    return Ok((
                        StatusCode::BAD_REQUEST,
                        json!({ "error": "Cannot upload a managed Codex login as native" }),
                    ));
                }
                if let Err(error) = super::validate_payload(provider, &payload) {
                    return Ok((StatusCode::BAD_REQUEST, json!({ "error": error })));
                }
                super::save(state, provider, &payload, &writer).await?;
            }
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        _ => Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Unknown login action" }),
        )),
    }
}
