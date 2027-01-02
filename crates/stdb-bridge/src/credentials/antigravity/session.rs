use crate::AppState;
use crate::credentials::non_empty_str;
use cloudroom_selfhost_protocol::credentials::Ticket;
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use uuid::Uuid;

pub(crate) struct AgyLoginRun {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    home_dir: PathBuf,
    started_at: Instant,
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
    drop(run.stdin);
    let _ = run.child.kill().await;
    let _ = tokio::fs::remove_dir_all(&run.home_dir).await;
}

pub(super) async fn handle(
    state: &AppState,
    body: &Map<String, Value>,
) -> Result<(StatusCode, Value), String> {
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    match action {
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

            let agy_bin = super::AGY;
            let ticket = Uuid::new_v4().to_string();
            let home_dir = std::env::temp_dir().join(format!("cloudroom-agy-login-{ticket}"));
            tokio::fs::DirBuilder::new()
                .mode(0o700)
                .create(&home_dir)
                .await
                .map_err(|e| format!("failed to create agy login temp dir: {e}"))?;

            let script_cmd = "exec /usr/bin/script -q -c 'stty cols 4000 2>/dev/null; exec \"$AGY_BIN\" acp --login --disable-telemetry' /dev/null";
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

            let stdin = child.stdin.take().ok_or("Missing agy stdin pipe")?;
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
                            let mut trim = acc.len() - 32_768;
                            while !acc.is_char_boundary(trim) {
                                trim += 1;
                            }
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
            let run = state.agy_logins.lock().await.remove(&ticket);
            let mut run =
                match Ticket::claim(run, |r| r.started_at.elapsed() >= Duration::from_secs(600)) {
                    Ticket::Pending(run) => run,
                    other => {
                        if let Ticket::Expired(run) = other {
                            cleanup_agy_run(run).await;
                        }
                        return Ok((
                            StatusCode::GONE,
                            json!({ "error": "This sign-in expired. Start sign-in again." }),
                        ));
                    }
                };
            if run
                .stdin
                .write_all(format!("{}\n", code.trim()).as_bytes())
                .await
                .is_err()
            {
                cleanup_agy_run(run).await;
                return Err("Antigravity login input closed".into());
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

            let oauth = super::parse_login(&raw)?;
            let payload = json!({ "oauth": oauth });
            let writer = state.authority.lock().await;
            super::sync(state, payload, true, &writer).await
        }
        "cancel" => {
            if let Some(ticket) = non_empty_str(body.get("ticket"))
                && let Some(run) = state.agy_logins.lock().await.remove(&ticket)
            {
                tokio::spawn(cleanup_agy_run(run));
            }
            Ok((StatusCode::OK, json!({ "cancelled": true })))
        }
        _ => Err("Unknown login session action".into()),
    }
}

pub(crate) async fn cancel_all(state: &AppState) {
    let runs = std::mem::take(&mut *state.agy_logins.lock().await);
    for (_, run) in runs {
        cleanup_agy_run(run).await;
    }
}
