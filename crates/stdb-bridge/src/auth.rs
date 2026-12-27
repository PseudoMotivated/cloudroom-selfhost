use crate::config::{BootstrapAuthPolicy, BridgeConfig};
use crate::stdb_client::{SandboxRecord, StateStore, StoreError};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use http::HeaderMap;
use ring::digest::{SHA256, digest};

/// Proof that a desktop/plugin request passed constant-time credential verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopPrincipal {
    AccountBasic { account_id: String },
    DesktopBearer,
}

/// Proof that a `/api/core/*` request passed constant-time token verification against
/// `sandbox.core_token` and matched `x-cloudroom-store`.
///
/// Handlers that accept `&VerifiedCoreSandbox` cannot be called with an unverified `SandboxRecord`.
#[derive(Debug, Clone)]
pub struct VerifiedCoreSandbox(SandboxRecord);

impl VerifiedCoreSandbox {
    #[must_use]
    pub fn record(&self) -> &SandboxRecord {
        &self.0
    }

    #[must_use]
    pub fn into_inner(self) -> SandboxRecord {
        self.0
    }
}

pub fn safe_equal(a: &str, b: &str) -> bool {
    let da = digest(&SHA256, a.as_bytes());
    let db = digest(&SHA256, b.as_bytes());
    let mut diff = 0u8;
    for (x, y) in da.as_ref().iter().zip(db.as_ref().iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn authorization_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

pub fn authenticate_desktop(headers: &HeaderMap, config: &BridgeConfig) -> Option<DesktopPrincipal> {
    let header = authorization_header(headers)?;

    if let Some(rest) = strip_prefix_ignore_ascii_case(header, "basic ") {
        let encoded = rest.trim();
        if encoded.is_empty() {
            return None;
        }
        let decoded_bytes = BASE64_STANDARD.decode(encoded).ok()?;
        let decoded = std::str::from_utf8(&decoded_bytes).ok()?;
        let (user_id, token) = decoded.split_once(':')?;
        if safe_equal(user_id, &config.account_id) && safe_equal(token, &config.desktop_token) {
            return Some(DesktopPrincipal::AccountBasic {
                account_id: config.account_id.clone(),
            });
        }
        return None;
    }

    if let Some(rest) = strip_prefix_ignore_ascii_case(header, "bearer ") {
        let token = rest.trim();
        if !token.is_empty() && safe_equal(token, &config.desktop_token) {
            return Some(DesktopPrincipal::DesktopBearer);
        }
        return None;
    }

    None
}

pub fn verify_desktop_auth(headers: &HeaderMap, config: &BridgeConfig) -> bool {
    authenticate_desktop(headers, config).is_some()
}

pub fn verify_bootstrap_auth(headers: &HeaderMap, config: &BridgeConfig) -> bool {
    match &config.bootstrap_auth {
        BootstrapAuthPolicy::OpenLocalOnly => true,
        BootstrapAuthPolicy::RequireToken(expected) => {
            let Some(header) = authorization_header(headers) else {
                return false;
            };
            let Some(rest) = strip_prefix_ignore_ascii_case(header, "bearer ") else {
                return false;
            };
            let presented = rest.trim();
            !presented.is_empty() && safe_equal(presented, expected)
        }
    }
}

pub async fn authenticate_core(
    headers: &HeaderMap,
    store: &dyn StateStore,
) -> Result<Option<VerifiedCoreSandbox>, StoreError> {
    let Some(header) = authorization_header(headers) else {
        return Ok(None);
    };
    let Some(rest) = strip_prefix_ignore_ascii_case(header, "bearer ") else {
        return Ok(None);
    };
    let token = rest.trim();
    let Some(store_id) = headers
        .get("x-cloudroom-store")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    if token.is_empty() {
        return Ok(None);
    }

    let Some(sandbox) = store.get_sandbox_by_store(store_id).await? else {
        return Ok(None);
    };
    if !safe_equal(token, &sandbox.core_token) {
        return Ok(None);
    }
    Ok(Some(VerifiedCoreSandbox(sandbox)))
}
