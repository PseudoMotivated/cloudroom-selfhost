mod proof;

use self::proof::CallerProofClient;
use crate::AppState;
use crate::auth::safe_equal;
use crate::stdb_client::MachineLifecycle;
use ring::digest::{SHA256, digest};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{info, warn};

const MAX_HEADER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GatePolicy {
    InstallerRead,
    MachineScoped,
    Deny,
}

fn canonicalize_path(raw_target: &str) -> Option<String> {
    let path_part = raw_target.split(['?', '#']).next()?;
    if !path_part.starts_with('/') {
        return None;
    }
    let lower = path_part.to_ascii_lowercase();
    if path_part.contains('\0')
        || path_part.contains('\\')
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return None;
    }
    let trimmed = if path_part.len() > 1 {
        path_part.trim_end_matches('/')
    } else {
        path_part
    };
    if trimmed == "/" {
        return Some("/".to_owned());
    }
    let mut segments = Vec::new();
    for segment in trimmed[1..].split('/') {
        if segment.is_empty() {
            return None;
        }
        let decoded = decode_percent(segment)?;
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.contains('\0')
        {
            return None;
        }
        segments.push(decoded);
    }
    Some(format!("/{}", segments.join("/")))
}

fn decode_percent(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn classify_route(method: &str, raw_target: &str) -> GatePolicy {
    let Some(path) = canonicalize_path(raw_target) else {
        return GatePolicy::Deny;
    };
    let verb = method.to_ascii_uppercase();
    if verb == "GET"
        && matches!(
            path.as_str(),
            "/install.sh" | "/install/room-runtime.tgz" | "/install/version"
        )
    {
        return GatePolicy::InstallerRead;
    }
    if path == "/internal/hosts/enroll-key" {
        return GatePolicy::Deny;
    }
    if path.starts_with("/internal/") || path.starts_with("/api/v1/") {
        return GatePolicy::MachineScoped;
    }
    GatePolicy::Deny
}

fn parse_upstream_authority(gui_url: &str) -> Result<(String, u16), String> {
    let without_scheme = gui_url
        .strip_prefix("http://")
        .ok_or_else(|| format!("CLOUDROOM_GUI_URL must use http:// loopback: {gui_url}"))?;
    let authority = without_scheme
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("invalid CLOUDROOM_GUI_URL: {gui_url}"))?;
    let (host, port_str) = authority
        .rsplit_once(':')
        .ok_or_else(|| format!("CLOUDROOM_GUI_URL requires explicit port: {gui_url}"))?;
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("invalid CLOUDROOM_GUI_URL port: {gui_url}"))?;
    Ok((host.to_owned(), port))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

async fn read_head(stream: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find_header_end(&buf) {
            let tail = buf.split_off(end);
            return Ok((buf, tail));
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err("request headers exceed 64 KiB".to_owned());
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|err| format!("reading headers: {err}"))?;
        if n == 0 {
            return Err("unexpected EOF before header terminator".to_owned());
        }
        let allowed = MAX_HEADER_BYTES - buf.len();
        buf.extend_from_slice(&chunk[..n.min(allowed)]);
    }
}

async fn write_json_error(stream: &mut TcpStream, status: u16, reason: &str, message: &str) {
    let body = serde_json::json!({ "error": message }).to_string();
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn authenticate_machine_token(
    state: &AppState,
    raw_token: &str,
) -> Result<Option<String>, String> {
    let trimmed = raw_token.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let token_hash = hex::encode(digest(&SHA256, trimmed.as_bytes()).as_ref());
    let machines = state
        .store
        .list_sandbox_machines()
        .await
        .map_err(|err| err.to_string())?;
    for machine in machines {
        if !matches!(
            machine.lifecycle,
            MachineLifecycle::Allocating | MachineLifecycle::Running
        ) {
            continue;
        }
        let (Some(expected_hash), Some(host_id)) = (&machine.gate_token_hash, &machine.host_id)
        else {
            continue;
        };
        if safe_equal(expected_hash, &token_hash) {
            return Ok(Some(host_id.clone()));
        }
    }
    Ok(None)
}

fn should_strip_header(lower_name: &str, is_ws_upgrade: bool) -> bool {
    matches!(
        lower_name,
        "host"
            | "x-cloudroom-caller"
            | "x-room-caller-token"
            | "x-room-gate-auth"
            | "x-room-gate-machine-id"
            | "x-bb-gate-auth"
            | "x-bb-gate-machine-id"
            | "x-room-connect-machine"
            | "x-bb-connect-machine"
    ) || (!is_ws_upgrade && lower_name == "connection")
}

fn build_forwarded_head(
    request_line: &str,
    headers: &[(String, String)],
    upstream_host: &str,
    caller_token: &str,
    policy: GatePolicy,
    host_id: &str,
    is_ws_upgrade: bool,
) -> Vec<u8> {
    let mut out = String::with_capacity(1024);
    out.push_str(request_line);
    out.push_str("\r\n");
    out.push_str(&format!("Host: {upstream_host}\r\n"));
    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if should_strip_header(&lower, is_ws_upgrade) {
            continue;
        }
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push_str("\r\n");
    }
    if !is_ws_upgrade {
        out.push_str("Connection: close\r\n");
    }
    out.push_str(&format!("x-cloudroom-caller: {caller_token}\r\n"));
    if policy == GatePolicy::MachineScoped {
        out.push_str("x-room-gate-auth: machine\r\n");
        out.push_str(&format!("x-room-gate-machine-id: {host_id}\r\n"));
    }
    out.push_str("\r\n");
    out.into_bytes()
}

fn response_needs_proof_refresh(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let Some(status_line) = lines.next() else {
        return false;
    };
    let status = status_line.split_whitespace().nth(1);
    if status != Some("401") {
        return false;
    }
    lines.any(|line| {
        line.split_once(':')
            .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("x-cloudroom-caller-proof"))
    })
}

async fn handle_connection(
    mut client: TcpStream,
    state: Arc<AppState>,
    proof_client: Arc<CallerProofClient>,
    upstream_host: String,
    upstream_port: u16,
) {
    let (head_bytes, body_prefix) = match read_head(&mut client).await {
        Ok(parts) => parts,
        Err(_) => return,
    };
    let head_str = match std::str::from_utf8(&head_bytes) {
        Ok(text) => text,
        Err(_) => {
            write_json_error(&mut client, 400, "Bad Request", "invalid header encoding").await;
            return;
        }
    };
    let mut lines = head_str.split("\r\n");
    let Some(request_line) = lines.next() else {
        write_json_error(&mut client, 400, "Bad Request", "missing request line").await;
        return;
    };
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(_version)) = (parts.next(), parts.next(), parts.next())
    else {
        write_json_error(&mut client, 400, "Bad Request", "malformed request line").await;
        return;
    };

    let mut headers = Vec::new();
    let mut machine_token: Option<String> = None;
    let mut has_upgrade = false;
    let mut content_length: usize = 0;
    let mut has_transfer_encoding = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            write_json_error(&mut client, 400, "Bad Request", "malformed header").await;
            return;
        };
        let key = name.trim();
        let val = value.trim();
        let lower = key.to_ascii_lowercase();
        if lower == "x-room-connect-machine" || lower == "x-bb-connect-machine" {
            if machine_token.is_none() && !val.is_empty() {
                machine_token = Some(val.to_owned());
            }
        } else if lower == "upgrade" && val.eq_ignore_ascii_case("websocket") {
            has_upgrade = true;
        } else if lower == "content-length" {
            content_length = val.parse::<usize>().unwrap_or(usize::MAX);
        } else if lower == "transfer-encoding" {
            has_transfer_encoding = true;
        }
        headers.push((key.to_owned(), val.to_owned()));
    }

    let Some(raw_token) = machine_token else {
        write_json_error(&mut client, 403, "Forbidden", "machine gate token required").await;
        return;
    };
    let host_id = match authenticate_machine_token(&state, &raw_token).await {
        Ok(Some(id)) => id,
        Ok(None) => {
            write_json_error(&mut client, 403, "Forbidden", "invalid machine gate token").await;
            return;
        }
        Err(err) => {
            write_json_error(&mut client, 503, "Service Unavailable", &err).await;
            return;
        }
    };

    let policy = classify_route(method, target);
    if policy == GatePolicy::Deny {
        write_json_error(
            &mut client,
            403,
            "Forbidden",
            "route is not permitted through the sandbox machine gate",
        )
        .await;
        return;
    }

    let is_ws_upgrade =
        has_upgrade && canonicalize_path(target).as_deref() == Some("/internal/ws");
    let can_retry = (is_ws_upgrade || (!has_transfer_encoding && content_length == 0))
        && body_prefix.len() <= MAX_HEADER_BYTES;

    let authority = format!("{upstream_host}:{upstream_port}");
    let mut caller_token = match proof_client.acquire(false).await {
        Ok(token) => token,
        Err(err) => {
            write_json_error(&mut client, 503, "Service Unavailable", &err).await;
            return;
        }
    };

    for attempt in 0..2 {
        let mut upstream = match TcpStream::connect((upstream_host.as_str(), upstream_port)).await {
            Ok(sock) => sock,
            Err(err) => {
                write_json_error(
                    &mut client,
                    502,
                    "Bad Gateway",
                    &format!("upstream GUI unreachable: {err}"),
                )
                .await;
                return;
            }
        };

        let forwarded = build_forwarded_head(
            request_line,
            &headers,
            &authority,
            &caller_token,
            policy,
            &host_id,
            is_ws_upgrade,
        );
        if upstream.write_all(&forwarded).await.is_err()
            || (!body_prefix.is_empty() && upstream.write_all(&body_prefix).await.is_err())
        {
            write_json_error(&mut client, 502, "Bad Gateway", "upstream write failed").await;
            return;
        }

        if attempt == 0 && can_retry {
            let Ok((resp_head, resp_tail)) = read_head(&mut upstream).await else {
                write_json_error(&mut client, 502, "Bad Gateway", "upstream response error").await;
                return;
            };
            if response_needs_proof_refresh(&resp_head) {
                proof_client.invalidate(&caller_token).await;
                match proof_client.acquire(true).await {
                    Ok(fresh) => {
                        caller_token = fresh;
                        continue;
                    }
                    Err(err) => {
                        write_json_error(&mut client, 503, "Service Unavailable", &err).await;
                        return;
                    }
                }
            }
            if client.write_all(&resp_head).await.is_err()
                || (!resp_tail.is_empty() && client.write_all(&resp_tail).await.is_err())
            {
                return;
            }
        }

        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return;
    }
}

pub async fn bind_machine_gate(state: &AppState) -> Result<Option<TcpListener>, String> {
    let port = state.config.machine_gate_port;
    if port == 0 {
        return Ok(None);
    }
    parse_upstream_authority(&state.config.gui_url)?;
    let addr = format!("127.0.0.1:{port}");
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|err| format!("failed to bind sandbox machine gate on {addr}: {err}"))?;
    Ok(Some(listener))
}

pub fn spawn_machine_gate(
    listener: TcpListener,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    let (upstream_host, upstream_port) = parse_upstream_authority(&state.config.gui_url)
        .expect("validated upstream GUI URL at bind time");
    let proof_client = Arc::new(CallerProofClient::new(
        state.config.gui_url.clone(),
        &state.config.gui_data_dir,
        state.http.clone(),
    ));
    let gate_port = state.config.machine_gate_port;
    info!(
        listen = %format!("http://127.0.0.1:{gate_port}"),
        upstream = %state.config.gui_url,
        "sandbox machine gate listening"
    );
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let state = state.clone();
                            let proof = proof_client.clone();
                            let host = upstream_host.clone();
                            tokio::spawn(async move {
                                handle_connection(stream, state, proof, host, upstream_port).await;
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "sandbox machine gate accept error");
                        }
                    }
                }
            }
        }
    })
}
