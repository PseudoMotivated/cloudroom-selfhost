use super::logins::inject_saved_logins;
use super::non_empty_str;
use super::sandboxes::safe_status;
use crate::AppState;
use cloudroom_lxc_driver::SandboxState;
use cloudroom_selfhost_protocol::DesiredSandboxState;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;

pub struct AgyLoginRun {
    pub child: tokio::process::Child,
    pub stdin: Option<tokio::process::ChildStdin>,
    pub home_dir: PathBuf,
    pub started_at: Instant,
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn extract_agy_sign_in_url(output: &str) -> Option<String> {
    let clean = strip_ansi_escapes(output);
    let mut rest = clean.as_str();
    while let Some(idx) = rest.find("https://") {
        let candidate_slice = &rest[idx..];
        let end = candidate_slice
            .find(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"' || c == '\'')
            .unwrap_or(candidate_slice.len());
        let url = &candidate_slice[..end];
        if let Ok(parsed) = reqwest::Url::parse(url)
            && matches!(
                parsed.host_str(),
                Some("accounts.google.com") | Some("antigravity.google")
            )
            && end < candidate_slice.len()
        {
            return Some(url.to_owned());
        }
        rest = &candidate_slice[8..];
    }
    None
}

async fn cleanup_agy_run(mut run: AgyLoginRun) {
    drop(run.stdin.take());
    let _ = run.child.kill().await;
    let _ = tokio::fs::remove_dir_all(&run.home_dir).await;
}

const AGY_LEVEL_ORDER: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

fn strip_effort_suffix_from_label(label: &str) -> String {
    let trimmed = label.trim();
    if let Some(open) = trimmed.rfind(" (")
        && trimmed.ends_with(')')
    {
        let inner = trimmed[open + 2..trimmed.len() - 1].to_ascii_lowercase();
        if matches!(
            inner.as_str(),
            "none" | "low" | "medium" | "high" | "xhigh" | "extra" | "extra high" | "max"
        ) {
            return trimmed[..open].trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn parse_agy_models_to_catalog(output: &str) -> Option<String> {
    let mut raw_rows: Vec<(String, String)> = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.rsplit('\r').next().unwrap_or(raw_line).trim();
        let Some((id_raw, label_raw)) = line.split_once('\t') else {
            continue;
        };
        let id = id_raw.trim();
        let label = label_raw.trim();
        if id.is_empty() || label.is_empty() || id.contains(char::is_whitespace) {
            continue;
        }
        raw_rows.push((id.to_owned(), label.to_owned()));
    }
    if raw_rows.is_empty() {
        return None;
    }

    let mut families: Vec<(String, String, Vec<String>)> = Vec::new();
    for (id, label) in &raw_rows {
        let (family, level) = id
            .rsplit_once('-')
            .filter(|(_, lvl)| AGY_LEVEL_ORDER.contains(lvl))
            .map_or((id.as_str(), "none"), |(base, lvl)| {
                let grouped = raw_rows.iter().any(|(other, _)| {
                    other != id
                        && other
                            .rsplit_once('-')
                            .is_some_and(|(name, l)| name == base && AGY_LEVEL_ORDER.contains(&l))
                });
                (if grouped { base } else { id.as_str() }, lvl)
            });

        if let Some((_, _, levels)) = families.iter_mut().find(|(f, _, _)| f == family) {
            if !levels.iter().any(|l| l == level) {
                levels.push(level.to_owned());
            }
        } else {
            let clean_label = if level == "none" {
                label.clone()
            } else {
                strip_effort_suffix_from_label(label)
            };
            families.push((family.to_owned(), clean_label, vec![level.to_owned()]));
        }
    }

    let mut lines = Vec::with_capacity(families.len());
    for (family, display_name, mut levels) in families {
        levels.sort_by_key(|l| {
            AGY_LEVEL_ORDER
                .iter()
                .position(|k| *k == l.as_str())
                .unwrap_or(usize::MAX)
        });
        let selected = if levels.iter().any(|l| l == "high") {
            "high".to_owned()
        } else {
            levels.first().cloned().unwrap_or_else(|| "none".to_owned())
        };
        lines.push(format!(
            "{family}\t{display_name}\t{}\t{selected}",
            levels.join(",")
        ));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

async fn probe_antigravity_catalog(oauth: &Value) -> Option<String> {
    let agy_bin = ["/usr/local/bin/agy", "/home/cloudroom/.local/bin/agy"]
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())?;
    let token_json = serde_json::to_string(oauth).ok()?;
    let tmp_home = PathBuf::from(format!("/tmp/cloudroom-agy-catalog-{}", Uuid::new_v4()));
    let agy_dir = tmp_home.join(".gemini").join("antigravity-cli");
    if tokio::fs::create_dir_all(&agy_dir).await.is_err() {
        return None;
    }
    let token_path = agy_dir.join("antigravity-oauth-token");
    if tokio::fs::write(&token_path, token_json.as_bytes())
        .await
        .is_err()
    {
        let _ = tokio::fs::remove_dir_all(&tmp_home).await;
        return None;
    }

    let out = tokio::time::timeout(
        Duration::from_secs(20),
        Command::new(agy_bin)
            .arg("models")
            .env("HOME", &tmp_home)
            .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&tmp_home).await;

    let Ok(Ok(output)) = out else {
        return None;
    };
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_agy_models_to_catalog(&text)
}

pub(super) async fn handle_antigravity(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let store = state.store.as_ref();
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    match action {
        "status" | "refresh" => {
            let logins = store.list_logins().await.map_err(|e| e.to_string())?;
            if let Some(saved) = logins.get("antigravity") {
                let email = saved
                    .get("email")
                    .or_else(|| saved.get("oauth").and_then(|o| o.get("id_token_email")))
                    .or_else(|| saved.get("oauth").and_then(|o| o.get("email")))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let mut catalog = saved
                    .get("catalog")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToOwned::to_owned);
                if (action == "refresh" || catalog.is_none())
                    && let Some(oauth) = saved.get("oauth")
                    && let Some(probed) = probe_antigravity_catalog(oauth).await
                {
                    let mut updated = saved.clone();
                    if let Some(obj) = updated.as_object_mut() {
                        obj.insert("catalog".to_owned(), Value::String(probed.clone()));
                        let _ = store.set_login("antigravity", &updated.to_string()).await;
                    }
                    catalog = Some(probed);
                }
                Ok((
                    StatusCode::OK,
                    json!({
                        "connected": true,
                        "email": email,
                        "catalog": catalog,
                        "refreshDue": false,
                    }),
                ))
            } else {
                Ok((
                    StatusCode::OK,
                    json!({
                        "connected": false,
                        "email": Value::Null,
                        "catalog": Value::Null,
                        "refreshDue": false,
                    }),
                ))
            }
        }
        "begin" => {
            {
                let mut map = state.agy_logins.lock().await;
                let stale: Vec<String> = map
                    .iter()
                    .filter(|(_, run)| run.started_at.elapsed() > Duration::from_secs(600))
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in stale {
                    if let Some(run) = map.remove(&k) {
                        tokio::spawn(cleanup_agy_run(run));
                    }
                }
            }

            let agy_bin = ["/usr/local/bin/agy", "/home/cloudroom/.local/bin/agy"]
                .into_iter()
                .find(|p| std::path::Path::new(p).is_file())
                .ok_or_else(|| "Antigravity CLI (agy) is not installed on this server.".to_owned())?;

            let ticket = Uuid::new_v4().to_string();
            let home_dir = PathBuf::from(format!("/tmp/cloudroom-agy-login-{ticket}"));
            tokio::fs::create_dir_all(&home_dir)
                .await
                .map_err(|e| format!("failed to create agy login temp dir: {e}"))?;

            let script_cmd = "cat | /usr/bin/script -q -c 'stty cols 4000 2>/dev/null; exec \"$AGY_BIN\" acp --login --disable-telemetry' /dev/null";
            let mut cmd = Command::new("/bin/sh");
            #[cfg(unix)]
            cmd.process_group(0);
            let mut child = cmd
                .arg("-c")
                .arg(script_cmd)
                .env("HOME", &home_dir)
                .env("AGY_BIN", agy_bin)
                .env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0")
                .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true")
                .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|e| format!("Could not start Antigravity CLI: {e}"))?;

            let stdin = child.stdin.take();
            let mut stdout = child
                .stdout
                .take()
                .ok_or_else(|| "Missing agy stdout pipe".to_owned())?;

            let mut acc = String::new();
            let mut buf = [0u8; 4096];
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut found_url: Option<String> = None;

            while Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, stdout.read(&mut buf)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if acc.len() > 32_768 {
                            let trim = acc.len() - 32_768;
                            acc.drain(..trim);
                        }
                        if let Some(url) = extract_agy_sign_in_url(&acc) {
                            found_url = Some(url);
                            break;
                        }
                    }
                    Ok(Err(_)) | Err(_) => break,
                }
            }

            tokio::spawn(async move {
                let mut drain = [0u8; 2048];
                while let Ok(n) = stdout.read(&mut drain).await {
                    if n == 0 {
                        break;
                    }
                }
            });

            let Some(url) = found_url else {
                cleanup_agy_run(AgyLoginRun {
                    child,
                    stdin,
                    home_dir,
                    started_at: Instant::now(),
                })
                .await;
                return Ok((
                    StatusCode::BAD_GATEWAY,
                    json!({ "error": "Antigravity did not show its Google sign-in link. Try again." }),
                ));
            };

            state.agy_logins.lock().await.insert(
                ticket.clone(),
                AgyLoginRun {
                    child,
                    stdin,
                    home_dir,
                    started_at: Instant::now(),
                },
            );

            Ok((
                StatusCode::OK,
                json!({
                    "ticket": ticket,
                    "url": url,
                }),
            ))
        }
        "complete" => {
            let Some(ticket) = non_empty_str(body.get("ticket")) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Missing sign-in ticket. Start sign-in again." }),
                ));
            };
            let Some(code) = non_empty_str(body.get("code")) else {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "Paste the code Google showed." }),
                ));
            };
            let run_opt = state.agy_logins.lock().await.remove(&ticket);
            let Some(mut run) = run_opt else {
                return Ok((
                    StatusCode::GONE,
                    json!({ "error": "This sign-in expired. Start sign-in again." }),
                ));
            };

            if let Some(mut stdin) = run.stdin.take() {
                let line = format!("{}\n", code.trim());
                let _ = stdin.write_all(line.as_bytes()).await;
                let _ = stdin.flush().await;
            }

            let token_path = run
                .home_dir
                .join(".gemini")
                .join("antigravity-cli")
                .join("antigravity-oauth-token");

            let deadline = Instant::now() + Duration::from_secs(60);
            let mut token_raw: Option<String> = None;
            while Instant::now() < deadline {
                if let Ok(text) = tokio::fs::read_to_string(&token_path).await
                    && !text.trim().is_empty()
                {
                    token_raw = Some(text);
                    break;
                }
                if let Ok(Some(_)) = run.child.try_wait() {
                    if let Ok(text) = tokio::fs::read_to_string(&token_path).await
                        && !text.trim().is_empty()
                    {
                        token_raw = Some(text);
                    }
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }

            cleanup_agy_run(run).await;

            let Some(raw) = token_raw else {
                return Ok((
                    StatusCode::OK,
                    json!({
                        "connected": false,
                        "restart": true,
                    }),
                ));
            };

            let oauth: Value = serde_json::from_str(&raw).map_err(|_| {
                "Antigravity wrote an unreadable token file. Start sign-in again.".to_owned()
            })?;
            let email = oauth
                .get("id_token_email")
                .or_else(|| oauth.get("email"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let catalog = probe_antigravity_catalog(&oauth).await;
            let payload = json!({
                "oauth": oauth,
                "email": email,
                "catalog": catalog,
            });
            store
                .set_login("antigravity", &payload.to_string())
                .await
                .map_err(|e| e.to_string())?;

            if let Ok(sandboxes) = store.list_sandboxes().await {
                for sbx in sandboxes {
                    if sbx.desired_state == DesiredSandboxState::Running
                        && safe_status(state, &sbx.sandbox_name).await == SandboxState::Running
                    {
                        inject_saved_logins(state, &sbx.sandbox_name).await;
                    }
                }
            }

            Ok((
                StatusCode::OK,
                json!({
                    "connected": true,
                    "email": email,
                    "catalog": catalog,
                    "restart": false,
                }),
            ))
        }
        "sync" => {
            let Some(oauth) = body.get("oauth") else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing oauth payload." })));
            };
            let catalog = body.get("catalog").and_then(Value::as_str);
            let email = oauth
                .get("id_token_email")
                .or_else(|| oauth.get("email"))
                .and_then(Value::as_str);
            let payload = json!({ "oauth": oauth, "catalog": catalog, "email": email });
            store
                .set_login("antigravity", &payload.to_string())
                .await
                .map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({
                    "connected": true,
                    "email": email,
                    "catalog": catalog,
                    "restart": false,
                }),
            ))
        }
        "key" => {
            let Some(api_key) = non_empty_str(body.get("apiKey")) else {
                return Ok((StatusCode::BAD_REQUEST, json!({ "error": "Missing apiKey." })));
            };
            let payload = json!({ "apiKey": api_key });
            store
                .set_login("antigravity", &payload.to_string())
                .await
                .map_err(|e| e.to_string())?;
            Ok((
                StatusCode::OK,
                json!({
                    "connected": true,
                    "email": Value::Null,
                    "catalog": Value::Null,
                }),
            ))
        }
        "cancel" => {
            if let Some(ticket) = non_empty_str(body.get("ticket"))
                && let Some(run) = state.agy_logins.lock().await.remove(&ticket)
            {
                tokio::spawn(cleanup_agy_run(run));
            }
            Ok((StatusCode::OK, json!({ "cancelled": true })))
        }
        "disconnect" => {
            let _ = store.delete_login("antigravity").await;
            Ok((
                StatusCode::OK,
                json!({ "connected": false, "catalog": Value::Null }),
            ))
        }
        _ => Ok((
            StatusCode::OK,
            json!({
                "connected": false,
                "email": Value::Null,
                "catalog": Value::Null,
            }),
        )),
    }
}
