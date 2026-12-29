use super::non_empty_str;
use super::settings::{get_settings, patch_settings};
use crate::stdb_client::SpacetimeStore;
use base64::Engine as _;
use http::StatusCode;
use serde_json::{Map, Value, json};
use uuid::Uuid;

fn decode_jwt_claims(jwt: &str) -> Option<Value> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub(super) async fn handle_codex_accounts(
    store: &SpacetimeStore,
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
