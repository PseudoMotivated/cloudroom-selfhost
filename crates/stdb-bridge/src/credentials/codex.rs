use super::non_empty_str;
use crate::AppState;
use base64::Engine as _;
use cloudroom_host_state::now_ms;
use cloudroom_selfhost_protocol::credentials::{
    Account, AccountEdit, AccountHealth, Accounts, AddSelection, Codex, Renewal,
};
use cloudroom_selfhost_protocol::time::unix_ms_to_iso8601;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::time::Duration;
use uuid::Uuid;

fn claims(jwt: &str) -> Option<Value> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(jwt.split('.').nth(1)?.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn expires_at(token: &str) -> Option<i64> {
    claims(token)?["exp"].as_i64()?.checked_mul(1000)
}

fn claim_email(id: &Value) -> Option<String> {
    non_empty_str(id.get("email"))
        .or_else(|| non_empty_str(id["https://api.openai.com/profile"].get("email")))
}

pub(super) async fn load(state: &AppState) -> Result<Accounts, String> {
    let settings = state
        .store
        .get_settings()
        .await
        .map_err(|e| e.to_string())?;
    let Some(raw) = settings.get("codexAccounts") else {
        return Ok(Accounts::default());
    };
    serde_json::from_value(raw.clone()).map_err(|_| "Invalid Codex account registry".into())
}

async fn persist(state: &AppState, accounts: &Accounts) -> Result<(), String> {
    let mut patch = Map::new();
    patch.insert("codexAccounts".into(), json!(accounts));
    state
        .store
        .patch_settings(patch)
        .await
        .map_err(|_| "Could not persist Codex accounts")?;
    Ok(())
}

pub(super) fn projection(source: Codex<'_>) -> Result<Option<Value>, String> {
    match source {
        Codex::Disconnected => Ok(None),
        Codex::Native(value) => {
            if value["OPENAI_API_KEY"].as_str().is_none_or(str::is_empty)
                && value["tokens"]["access_token"]
                    .as_str()
                    .is_none_or(str::is_empty)
            {
                return Err("Invalid native Codex login".into());
            }
            Ok(Some(value.clone()))
        }
        Codex::Managed(a) => {
            if !a.is_healthy() {
                return Ok(None);
            }
            Ok(Some(json!({
                "auth_mode": "chatgpt",
                "OPENAI_API_KEY": null,
                "last_refresh": unix_ms_to_iso8601(a.refreshed_at),
                "tokens": {
                    "id_token": a.id_token,
                    "access_token": a.access_token,
                    "account_id": a.account_id,
                    "refresh_token": ""
                }
            })))
        }
    }
}

pub(super) fn identity(value: &Value) -> String {
    let tokens = &value["tokens"];
    let id = claims(tokens["id_token"].as_str().unwrap_or_default()).unwrap_or_default();
    let auth = &id["https://api.openai.com/auth"];
    let user = [
        &auth["chatgpt_user_id"],
        &auth["user_id"],
        &id["sub"],
        &id["email"],
        &id["https://api.openai.com/profile"]["email"],
    ]
    .into_iter()
    .find_map(Value::as_str);
    json!([tokens["account_id"], user, value["OPENAI_API_KEY"]]).to_string()
}

fn parse_account(body: &Map<String, Value>) -> Result<Account, String> {
    let tokens = body
        .get("tokens")
        .and_then(Value::as_object)
        .ok_or("Missing tokens")?;
    let read = |key: &str| non_empty_str(tokens.get(key)).ok_or_else(|| format!("Missing {key}"));
    let access_token = read("access_token")?;
    let id_token = read("id_token")?;
    let refresh_token = read("refresh_token")?;
    let id = claims(&id_token).ok_or("Invalid Codex ID token")?;
    let access = claims(&access_token).ok_or("Invalid Codex access token")?;
    let auth = |key: &str| {
        [&id, &access]
            .into_iter()
            .find_map(|v| non_empty_str(v["https://api.openai.com/auth"].get(key)))
    };
    let email = claim_email(&id);
    Ok(Account {
        id: format!("cdx_{}", Uuid::new_v4().simple()),
        name: non_empty_str(body.get("name")).or_else(|| email.clone()),
        email,
        plan: auth("chatgpt_plan_type"),
        account_id: Some(auth("chatgpt_account_id").ok_or("Missing Codex account ID")?),
        expires_at: Some(expires_at(&access_token).ok_or("Missing access token expiry")?),
        access_token,
        id_token,
        refresh_token,
        refreshed_at: now_ms(),
        health: AccountHealth::Healthy,
    })
}

fn edit(body: &Map<String, Value>, has_native: bool) -> Result<Option<AccountEdit>, String> {
    let id = || non_empty_str(body.get("id")).ok_or("Missing Codex account ID");
    Ok(Some(
        match body.get("action").and_then(Value::as_str).unwrap_or("list") {
            "list" => return Ok(None),
            "add" => {
                let selection = match body.get("use") {
                    Some(Value::Bool(true)) => AddSelection::Select,
                    Some(Value::Bool(false)) => AddSelection::KeepCurrent,
                    None | Some(Value::Null) if !has_native => AddSelection::SelectIfUnselected,
                    None | Some(Value::Null) => AddSelection::KeepCurrent,
                    _ => return Err("Invalid use flag".into()),
                };
                AccountEdit::Add {
                    account: Box::new(parse_account(body)?),
                    selection,
                }
            }
            "use" => AccountEdit::Use(if body.get("id") == Some(&Value::Null) {
                None
            } else {
                Some(id()?)
            }),
            "remove" => AccountEdit::Remove(id()?),
            "rename" => AccountEdit::Rename(id()?, non_empty_str(body.get("name"))),
            "move" => AccountEdit::Move {
                id: id()?,
                up: match body.get("direction").and_then(Value::as_str) {
                    Some("up") => true,
                    Some("down") => false,
                    _ => return Err("Invalid move direction".into()),
                },
            },
            _ => return Err("Unknown Codex action".into()),
        },
    ))
}

pub(crate) async fn handle_codex_accounts(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let writer = state.authority.lock().await;
    let mut accounts = load(state).await?;
    let logins = state
        .store
        .list_logins()
        .await
        .map_err(|e| e.to_string())?;
    let native = logins.get("codex");
    let edited = match edit(body, native.is_some()).and_then(|edit| match edit {
        Some(edit) => {
            accounts.edit(edit)?;
            if let Some(native) = native {
                accounts.reject_duplicate_native(native)?;
            }
            Ok(true)
        }
        None => Ok(false),
    }) {
        Err(error) => return Ok((StatusCode::BAD_REQUEST, json!({ "error": error }))),
        Ok(changed) => {
            if changed {
                persist(state, &accounts).await?;
            }
            changed
        }
    };
    let renewed = match renew(state, &mut accounts).await {
        Ok(changed) => changed,
        Err(error) => {
            tracing::warn!(%error, "transient Codex renewal failure during account operation");
            false
        }
    };
    if edited || renewed {
        super::distribute(state, &writer).await?;
    }
    Ok((StatusCode::OK, accounts.public()))
}

pub(super) async fn renew(state: &AppState, accounts: &mut Accounts) -> Result<bool, String> {
    let mut failure = None;
    let mut changed = false;
    for mut account in accounts.entries().to_vec() {
        if let Some(expiry) = expires_at(&account.access_token) {
            account.expires_at = Some(expiry);
        }
        if !matches!(account.renewal(now_ms()), Renewal::Due) {
            continue;
        }
        if let Err(e) = exchange(state, &mut account).await {
            failure = Some(e);
            continue;
        }
        accounts.replace(account)?;
        persist(state, accounts).await?;
        changed = true;
    }
    match failure {
        Some(err) => Err(err),
        None => Ok(changed),
    }
}

async fn exchange(state: &AppState, account: &mut Account) -> Result<(), String> {
    let response = state
        .http
        .post("https://auth.openai.com/oauth/token")
        .timeout(Duration::from_secs(20))
        .json(&json!({
            "grant_type": "refresh_token",
            "client_id": "app_EMoamEEZ73f0CkXaXp7hrann",
            "refresh_token": account.refresh_token
        }))
        .send()
        .await
        .map_err(|_| "Codex renewal unavailable")?;
    let status = response.status();
    let data = response
        .json::<Value>()
        .await
        .map_err(|_| "Unreadable Codex renewal response")?;
    if !status.is_success() {
        let code = data["error"]["code"]
            .as_str()
            .or_else(|| data["error"].as_str());
        if matches!(
            code,
            Some(
                "invalid_grant"
                    | "refresh_token_expired"
                    | "refresh_token_reused"
                    | "refresh_token_invalidated"
            )
        ) {
            account.health = AccountHealth::failed("Codex sign-in was rejected. Sign in again.")?;
            return Ok(());
        }
        return Err(format!("Codex renewal returned {status}"));
    }
    let access = non_empty_str(data.get("access_token")).ok_or("Missing renewed access token")?;
    let expiry = expires_at(&access).ok_or("Missing renewed token expiry")?;
    if let Some(token) = non_empty_str(data.get("refresh_token")) {
        account.refresh_token = token;
    }
    if let Some(token) = non_empty_str(data.get("id_token")) {
        if let Some(id_claims) = claims(&token) {
            if let Some(email) = claim_email(&id_claims) {
                account.email = Some(email);
            }
            if let Some(plan) =
                non_empty_str(id_claims["https://api.openai.com/auth"].get("chatgpt_plan_type"))
            {
                account.plan = Some(plan);
            }
        }
        account.id_token = token;
    }
    if let Some(access_claims) = claims(&access)
        && let Some(plan) =
            non_empty_str(access_claims["https://api.openai.com/auth"].get("chatgpt_plan_type"))
    {
        account.plan = Some(plan);
    }
    account.expires_at = Some(expiry);
    account.access_token = access;
    account.health = AccountHealth::Healthy;
    account.refreshed_at = now_ms();
    Ok(())
}
