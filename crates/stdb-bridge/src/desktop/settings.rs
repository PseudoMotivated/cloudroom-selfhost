use super::logins::parse_github_login;
use super::{json_response, non_empty_str};
use crate::AppState;
use crate::auth::verify_bootstrap_auth;
use crate::config::BridgeConfig;
use crate::stdb_client::{LoopRecord, StateStore, StoreError, now_ms, unix_ms_to_iso8601};
use axum::response::Response;
use cloudroom_selfhost_protocol::{AutoDeletePolicy, LoopKind, LoopMode, LoopOrigin, ThreadAccessLevel};
use http::{HeaderMap, StatusCode};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::time::Duration;
use uuid::Uuid;

fn hint_for_value(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() >= 8 {
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("…{tail}")
    } else {
        "set".to_owned()
    }
}

pub fn unlimited_usage_response() -> Value {
    json!({
        "plan": "self-hosted",
        "credits": 0,
        "credits_limit": 999_999,
        "resets_at": null,
        "extra_credits": 0,
        "extra_credits_total": 0,
        "call_eligible": true,
        "threads_left": 999_999,
        "threads_hour_left": 999_999,
        "recheck_seconds": 600,
        "burning": []
    })
}

fn build_handoff_response(config: &BridgeConfig) -> Value {
    json!({
        "account": {
            "id": config.account_id,
            "email": config.account_email
        },
        "sandboxes": {
            "token": config.desktop_token
        }
    })
}

pub(super) fn handle_handoff(headers: &HeaderMap, config: &BridgeConfig) -> Response {
    if !verify_bootstrap_auth(headers, config) {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Bootstrap token required.", "code": "bootstrap_unauthorized" }),
        );
    }
    json_response(StatusCode::OK, build_handoff_response(config))
}

pub(super) async fn get_settings(store: &dyn StateStore) -> Result<Map<String, Value>, StoreError> {
    let raw = store.get_config("settings").await?;
    let Some(raw) = raw else {
        return Ok(Map::new());
    };
    Ok(serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default())
}

pub(super) async fn patch_settings(
    store: &dyn StateStore,
    patch: Map<String, Value>,
) -> Result<Map<String, Value>, StoreError> {
    let mut current = get_settings(store).await?;
    for (k, v) in patch {
        current.insert(k, v);
    }
    let encoded = serde_json::to_string(&Value::Object(current.clone()))?;
    store.set_config("settings", &encoded).await?;
    Ok(current)
}

fn parse_iso8601_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(secs * 1_000)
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

async fn build_environment_response(store: &dyn StateStore) -> Result<Map<String, Value>, StoreError> {
    let settings = get_settings(store).await?;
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
        json!(settings.get("envCommitEmail").and_then(Value::as_str).unwrap_or("")),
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

pub(super) async fn handle_environment(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    match action {
        "set" => {
            if let Some(vars) = body.get("variables").and_then(Value::as_object) {
                for (k, v) in vars {
                    if let Some(s) = v.as_str() {
                        store
                            .set_env_secret(k, s)
                            .await
                            .map_err(|e| e.to_string())?;
                    }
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
            patch_settings(store, patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "commitEmail" => {
            let mut patch = Map::new();
            patch.insert(
                "envCommitEmail".to_owned(),
                json!(body.get("email").and_then(Value::as_str).unwrap_or("")),
            );
            patch_settings(store, patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "addRepo" => {
            if let Some(repo) = body
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let settings = get_settings(store).await.map_err(|e| e.to_string())?;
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
                repos.insert(repo.to_owned());
                let mut patch = Map::new();
                patch.insert("envRepos".to_owned(), json!(repos.into_iter().collect::<Vec<_>>()));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        "removeRepo" => {
            if let Some(repo) = body
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let settings = get_settings(store).await.map_err(|e| e.to_string())?;
                let repos: Vec<String> = settings
                    .get("envRepos")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .filter(|r| *r != repo)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let mut patch = Map::new();
                patch.insert("envRepos".to_owned(), json!(repos));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        "mcp" => {
            let settings = get_settings(store).await.map_err(|e| e.to_string())?;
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
            patch_settings(store, patch)
                .await
                .map_err(|e| e.to_string())?;
        }
        "repoSync" => {
            if let Some(repo) = body
                .get("repo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let settings = get_settings(store).await.map_err(|e| e.to_string())?;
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
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        "githubBranches" => {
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
            if response.status() == reqwest::StatusCode::NOT_FOUND
                || response.status() == reqwest::StatusCode::UNAUTHORIZED
                || response.status() == reqwest::StatusCode::FORBIDDEN
            {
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
            return Ok((StatusCode::OK, Value::Object(resp)));
        }
        "githubRepos" => {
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
                        let Some(full_name) = item.get("full_name").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        available.push(Value::String(full_name.to_owned()));
                        if let Some(id) = item.get("id").and_then(Value::as_i64) {
                            ids.insert(full_name.to_owned(), json!(id));
                        }
                        if let Some(ts) = item
                            .get("pushed_at")
                            .and_then(Value::as_str)
                            .and_then(parse_iso8601_ms)
                        {
                            pushed.insert(full_name.to_owned(), json!(ts));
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
            return Ok((StatusCode::OK, Value::Object(resp)));
        }
        _ => {}
    }

    build_environment_response(store)
        .await
        .map(|obj| (StatusCode::OK, Value::Object(obj)))
        .map_err(|e| e.to_string())
}

fn format_loop_for_api(rec: &LoopRecord) -> Value {
    let payload = &rec.payload;
    let schedule = &rec.schedule;
    let origin = LoopOrigin::from_opt_str(payload.get("origin").and_then(Value::as_str));
    let kind = LoopKind::from_opt_str(payload.get("kind").and_then(Value::as_str));
    let secrets = payload.get("secrets").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
    });
    json!({
        "id": rec.id,
        "thread_id": payload.get("thread_id").and_then(Value::as_str).unwrap_or(""),
        "session_id": payload.get("session_id").and_then(Value::as_str),
        "project_id": if rec.project_id.is_empty() { None } else { Some(rec.project_id.as_str()) },
        "name": rec.name,
        "prompt": payload.get("prompt").and_then(Value::as_str).unwrap_or(""),
        "cron": schedule.get("cron").and_then(Value::as_str),
        "timezone": schedule.get("timezone").and_then(Value::as_str).unwrap_or("UTC"),
        "run_at": schedule.get("run_at").and_then(Value::as_str),
        "enabled": !rec.mode.is_paused(),
        "next_run_at": schedule.get("next_run_at").and_then(Value::as_str),
        "last_run_at": rec.last_run_at_ms.map(unix_ms_to_iso8601),
        "last_error": null,
        "failures": 0,
        "runs": payload.get("runs").and_then(Value::as_u64).unwrap_or(0),
        "origin": origin.as_str(),
        "created_at": unix_ms_to_iso8601(rec.created_at_ms),
        "updated_at": unix_ms_to_iso8601(rec.updated_at_ms),
        "kind": kind.as_str(),
        "new_thread": payload.get("new_thread").and_then(Value::as_bool).unwrap_or(false),
        "script": payload.get("script").and_then(Value::as_str),
        "secrets": secrets,
        "allow_mac": payload.get("allow_mac").and_then(Value::as_bool),
        "priority": payload.get("priority").and_then(Value::as_i64).unwrap_or(2),
        "pin_model": payload.get("pin_model").and_then(Value::as_bool).unwrap_or(false),
        "schedule": rec.schedule,
        "payload": rec.payload
    })
}

pub(super) async fn handle_automations(
    store: &dyn StateStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body.get("action").and_then(Value::as_str).unwrap_or("list");
    match action {
        "list" => {
            let thread_filter = body.get("thread").and_then(Value::as_str);
            let project_filter = body.get("project").and_then(Value::as_str);
            let loops: Vec<Value> = store
                .list_loops()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter(|l| {
                    if let Some(tf) = thread_filter
                        && l.payload.get("thread_id").and_then(Value::as_str) != Some(tf)
                    {
                        return false;
                    }
                    if let Some(pf) = project_filter
                        && l.project_id != pf
                    {
                        return false;
                    }
                    true
                })
                .map(|l| format_loop_for_api(&l))
                .collect();
            Ok((StatusCode::OK, json!({ "automations": loops })))
        }
        "create" => {
            let now = now_ms();
            let id = non_empty_str(body.get("id"))
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            let mut schedule = body
                .get("schedule")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for key in ["cron", "timezone", "run_at", "next_run_at"] {
                if let Some(v) = body.get(key) {
                    schedule.insert(key.to_owned(), v.clone());
                }
            }
            let mut payload = body
                .get("payload")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let thread_id = body
                .get("thread")
                .or_else(|| body.get("thread_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let session_id = body
                .get("session")
                .or_else(|| body.get("session_id"))
                .and_then(Value::as_str);
            payload.insert("thread_id".to_owned(), json!(thread_id));
            payload.insert("session_id".to_owned(), json!(session_id));
            payload.insert(
                "prompt".to_owned(),
                json!(body.get("prompt").and_then(Value::as_str).unwrap_or("")),
            );
            payload.insert(
                "new_thread".to_owned(),
                json!(body.get("new_thread").and_then(Value::as_bool).unwrap_or(false)),
            );
            payload.insert(
                "script".to_owned(),
                json!(body.get("script").and_then(Value::as_str)),
            );
            payload.insert(
                "secrets".to_owned(),
                body.get("secrets")
                    .filter(|v| v.is_array())
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            payload.insert(
                "allow_mac".to_owned(),
                json!(body.get("allow_mac").and_then(Value::as_bool)),
            );
            payload.insert(
                "origin".to_owned(),
                json!(LoopOrigin::from_opt_str(body.get("origin").and_then(Value::as_str)).as_str()),
            );
            payload.insert(
                "kind".to_owned(),
                json!(LoopKind::from_opt_str(body.get("kind").and_then(Value::as_str)).as_str()),
            );
            payload.insert(
                "priority".to_owned(),
                json!(body.get("priority").and_then(Value::as_i64).unwrap_or(2)),
            );
            payload.insert(
                "pin_model".to_owned(),
                json!(body.get("pin_model").and_then(Value::as_bool).unwrap_or(false)),
            );
            payload.insert("runs".to_owned(), json!(0));

            let project_id = body
                .get("project")
                .or_else(|| body.get("project_id"))
                .and_then(Value::as_str)
                .unwrap_or("personal")
                .to_owned();
            let name = non_empty_str(body.get("name")).unwrap_or_else(|| "Loop".to_owned());
            let paused = body.get("enabled").and_then(Value::as_bool) == Some(false)
                || body.get("paused").and_then(Value::as_bool) == Some(true);
            let interval_secs = body
                .get("interval_secs")
                .and_then(Value::as_u64)
                .or_else(|| schedule.get("interval_secs").and_then(Value::as_u64));

            let mode = LoopMode::from_parts(paused, interval_secs.unwrap_or(0));

            let rec = store
                .upsert_loop(LoopRecord {
                    id,
                    project_id,
                    name,
                    schedule,
                    payload,
                    mode,
                    created_at_ms: now,
                    updated_at_ms: now,
                    last_run_at_ms: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "automation": format_loop_for_api(&rec) })))
        }
        "update" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let Some(mut existing) = store.get_loop(&id).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Loop not found." })));
            };
            if let Some(sched) = body.get("schedule").and_then(Value::as_object) {
                for (k, v) in sched {
                    existing.schedule.insert(k.clone(), v.clone());
                }
            }
            for key in ["cron", "timezone", "run_at", "next_run_at"] {
                if let Some(v) = body.get(key) {
                    existing.schedule.insert(key.to_owned(), v.clone());
                }
            }
            if let Some(pl) = body.get("payload").and_then(Value::as_object) {
                for (k, v) in pl {
                    existing.payload.insert(k.clone(), v.clone());
                }
            }
            for key in ["prompt", "script", "allow_mac", "priority", "pin_model", "computer"] {
                if let Some(v) = body.get(key) {
                    existing.payload.insert(key.to_owned(), v.clone());
                }
            }
            let next_paused = if let Some(enabled) = body.get("enabled").and_then(Value::as_bool) {
                !enabled
            } else if let Some(paused) = body.get("paused").and_then(Value::as_bool) {
                paused
            } else {
                existing.mode.is_paused()
            };
            let next_interval = body
                .get("interval_secs")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| existing.mode.interval_secs());
            existing.mode = LoopMode::from_parts(next_paused, next_interval);
            if let Some(name) = non_empty_str(body.get("name")) {
                existing.name = name;
            }
            if let Some(project) = body.get("project").and_then(Value::as_str) {
                existing.project_id = project.to_owned();
            }
            existing.updated_at_ms = now_ms();
            let updated = store.upsert_loop(existing).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "automation": format_loop_for_api(&updated) }),
            ))
        }
        "delete" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let deleted = store.delete_loop(&id).await.map_err(|e| e.to_string())?;
            Ok((StatusCode::OK, json!({ "ok": true, "deleted": deleted })))
        }
        "run" => {
            let Some(id) = non_empty_str(body.get("id")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing loop id." })));
            };
            let Some(mut existing) = store.get_loop(&id).await.map_err(|e| e.to_string())? else {
                return Ok((StatusCode::NOT_FOUND, json!({ "error": "Loop not found." })));
            };
            let now = now_ms();
            let prev_runs = existing
                .payload
                .get("runs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            existing.payload.insert("runs".to_owned(), json!(prev_runs + 1));
            existing.last_run_at_ms = Some(now);
            existing.updated_at_ms = now;
            let updated = store.upsert_loop(existing).await.map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({ "ok": true, "automation": format_loop_for_api(&updated) }),
            ))
        }
        "archived" => {
            let thread = body.get("thread").and_then(Value::as_str).unwrap_or("");
            if !thread.is_empty() {
                let now = now_ms();
                for mut rec in store.list_loops().await.map_err(|e| e.to_string())? {
                    if rec.payload.get("thread_id").and_then(Value::as_str) == Some(thread)
                        && let LoopMode::Active(secs) = rec.mode
                    {
                        rec.mode = LoopMode::Paused(secs);
                        rec.updated_at_ms = now;
                        store.upsert_loop(rec).await.map_err(|e| e.to_string())?;
                    }
                }
            }
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        "settings" => {
            let settings = get_settings(store).await.map_err(|e| e.to_string())?;
            let mut current = settings
                .get("automationSettings")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut changed = false;
            for (k, v) in body {
                if k != "action" {
                    current.insert(k.clone(), v.clone());
                    changed = true;
                }
            }
            if changed {
                let mut patch = Map::new();
                patch.insert("automationSettings".to_owned(), Value::Object(current.clone()));
                patch_settings(store, patch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            Ok((StatusCode::OK, Value::Object(current)))
        }
        "runs" | "tokens" => Ok((StatusCode::OK, json!({ "runs": [] }))),
        "history" => Ok((StatusCode::OK, json!({ "history": [] }))),
        "events" => Ok((StatusCode::OK, json!({ "events": [] }))),
        "reports" => Ok((StatusCode::OK, json!({ "reports": [] }))),
        "averages" => Ok((StatusCode::OK, json!({ "averages": [] }))),
        "loop_keys" => Ok((StatusCode::OK, json!({ "keys": [] }))),
        "experimental_agents" => Ok((StatusCode::OK, json!({ "agents": [] }))),
        "ack" | "hook" | "unhook" | "env" | "report" => {
            Ok((StatusCode::OK, json!({ "ok": true })))
        }
        _ => Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("Unknown automations action: {action}") }),
        )),
    }
}

pub(super) async fn handle_thread_access(
    store: &dyn StateStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = get_settings(store).await.map_err(|e| e.to_string())?;
    let current = settings
        .get("threadAccessLevel")
        .and_then(Value::as_str)
        .and_then(|s| ThreadAccessLevel::parse(s).ok())
        .unwrap_or(ThreadAccessLevel::Full);
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    if action == "get" {
        return Ok((StatusCode::OK, json!({ "level": current.as_str() })));
    }
    let raw_requested = body.get("level").and_then(Value::as_str).unwrap_or("");
    let Ok(requested) = ThreadAccessLevel::parse(raw_requested) else {
        return Ok((
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid thread access level." }),
        ));
    };
    let next = if action == "lower" {
        current.lower_to(requested)
    } else {
        requested
    };
    let mut patch = Map::new();
    patch.insert("threadAccessLevel".to_owned(), json!(next.as_str()));
    patch_settings(store, patch)
        .await
        .map_err(|e| e.to_string())?;
    Ok((StatusCode::OK, json!({ "level": next.as_str() })))
}

pub(super) async fn handle_auto_delete(
    store: &dyn StateStore,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let settings = get_settings(store).await.map_err(|e| e.to_string())?;
    let action = body.get("action").and_then(Value::as_str).unwrap_or("get");
    if action == "deleted" {
        return Ok((StatusCode::OK, json!({ "threads": [] })));
    }
    if action == "set" {
        let days_val = body.get("days").unwrap_or(&Value::Null);
        let Ok(policy) = AutoDeletePolicy::from_json(days_val) else {
            return Ok((
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid auto-delete days value." }),
            ));
        };
        let encoded = policy.to_json();
        let mut patch = Map::new();
        patch.insert("autoDeleteDays".to_owned(), encoded.clone());
        patch_settings(store, patch)
            .await
            .map_err(|e| e.to_string())?;
        return Ok((
            StatusCode::OK,
            json!({ "days": encoded, "kept": null, "plan": null, "upgrade": null }),
        ));
    }
    let policy = settings
        .get("autoDeleteDays")
        .and_then(|v| AutoDeletePolicy::from_json(v).ok())
        .unwrap_or(AutoDeletePolicy::Never);
    Ok((
        StatusCode::OK,
        json!({ "days": policy.to_json(), "kept": null, "plan": null, "upgrade": null }),
    ))
}
