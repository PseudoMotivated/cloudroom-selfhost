use super::non_empty_str;
use crate::AppState;
use crate::credentials::parse_github_login;
use crate::stdb_client::{SpacetimeStore, StoreError};
use cloudroom_selfhost_protocol::parse_iso8601_unix_secs;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

fn hint_for_value(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 8 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("…{tail}")
    } else {
        "set".to_owned()
    }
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

async fn build_environment_response(
    store: &SpacetimeStore,
) -> Result<Map<String, Value>, StoreError> {
    let settings = store.get_settings().await?;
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
        json!(
            settings
                .get("envCommitEmail")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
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

async fn apply_repo_sync(store: &SpacetimeStore, body: &Map<String, Value>) -> Result<(), String> {
    let Some(repo) = body
        .get("repo")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let settings = store.get_settings().await.map_err(|e| e.to_string())?;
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
    store
        .patch_settings(patch)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn apply_repo_list_change(
    store: &SpacetimeStore,
    body: &Map<String, Value>,
    add: bool,
) -> Result<(), String> {
    let Some(repo) = body
        .get("repo")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let settings = store.get_settings().await.map_err(|e| e.to_string())?;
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
    if add {
        repos.insert(repo.to_owned());
    } else {
        repos.remove(repo);
    }
    let mut patch = Map::new();
    patch.insert(
        "envRepos".to_owned(),
        json!(repos.into_iter().collect::<Vec<_>>()),
    );
    store
        .patch_settings(patch)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

async fn handle_github_branches(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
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
    if matches!(
        response.status(),
        reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::UNAUTHORIZED
            | reqwest::StatusCode::FORBIDDEN
    ) {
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
    Ok((StatusCode::OK, Value::Object(resp)))
}

async fn handle_github_repos(state: &AppState) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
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
                let Some(full_name) = item.get("full_name").and_then(Value::as_str) else {
                    continue;
                };
                available.push(Value::String(full_name.to_owned()));
                if let Some(id) = item.get("id").and_then(Value::as_i64) {
                    ids.insert(full_name.to_owned(), json!(id));
                }
                if let Some(secs) = item
                    .get("pushed_at")
                    .and_then(Value::as_str)
                    .and_then(|s| parse_iso8601_unix_secs(s).ok())
                {
                    pushed.insert(full_name.to_owned(), json!(secs * 1_000));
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
    Ok((StatusCode::OK, Value::Object(resp)))
}

pub(super) async fn handle_environment(
    state: &AppState,
    body: &Map<String, Value>,
    writer: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    match action {
        "set" => {
            if let Some(vars) = body.get("variables").and_then(Value::as_object) {
                let mut validated = Vec::with_capacity(vars.len());
                for (k, v) in vars {
                    let Some(s) = v.as_str() else {
                        return Ok((
                            StatusCode::BAD_REQUEST,
                            json!({ "error": format!("Invalid environment value for {k}") }),
                        ));
                    };
                    if let Err(err) = cloudroom_selfhost_protocol::validate_env_key(k) {
                        return Ok((
                            StatusCode::BAD_REQUEST,
                            json!({ "error": err.to_string() }),
                        ));
                    }
                    if let Err(err) = cloudroom_selfhost_protocol::validate_env_value(s) {
                        return Ok((
                            StatusCode::BAD_REQUEST,
                            json!({ "error": err.to_string() }),
                        ));
                    }
                    validated.push((k.as_str(), s));
                }
                for (k, s) in validated {
                    store
                        .set_env_secret(k, s)
                        .await
                        .map_err(|e| e.to_string())?;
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
            store
                .patch_settings(patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "commitEmail" => {
            let mut patch = Map::new();
            patch.insert(
                "envCommitEmail".to_owned(),
                json!(body.get("email").and_then(Value::as_str).unwrap_or("")),
            );
            store
                .patch_settings(patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "addRepo" => apply_repo_list_change(store, body, true).await?,
        "removeRepo" => apply_repo_list_change(store, body, false).await?,
        "mcp" => {
            let settings = store.get_settings().await.map_err(|e| e.to_string())?;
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
            store
                .patch_settings(patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "repoSync" => apply_repo_sync(store, body).await?,
        "githubBranches" => return handle_github_branches(state, body).await,
        "githubRepos" => return handle_github_repos(state).await,
        _ => {}
    }

    if matches!(action, "set" | "remove" | "mcp" | "commitEmail") {
        crate::credentials::distribute(state, writer).await?;
    }
    build_environment_response(store)
        .await
        .map(|obj| (StatusCode::OK, Value::Object(obj)))
        .map_err(|e| e.to_string())
}
