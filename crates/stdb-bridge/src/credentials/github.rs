use cloudroom_selfhost_protocol::credentials::GithubLogin;
use serde_json::Value;
use std::time::Duration;

pub(crate) fn parse_github_login(val: &Value) -> Option<GithubLogin> {
    GithubLogin::parse(val)
}

pub(super) async fn fetch_github_profile(
    client: &reqwest::Client,
    token: &str,
) -> Option<(String, Option<String>, Option<String>, bool)> {
    let resp = client
        .get("https://api.github.com/user")
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "cloudroom-selfhost")
        .header("Authorization", format!("Bearer {token}"))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let scopes = resp
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let missing_workflow = scopes
        .as_deref()
        .map(|s| {
            !s.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("workflow"))
        })
        .unwrap_or(false);
    let body: Value = resp.json().await.ok()?;
    let login = body.get("login").and_then(Value::as_str)?.to_owned();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let avatar_url = body
        .get("avatar_url")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    Some((login, name, avatar_url, missing_workflow))
}

pub(super) fn format_gh_hosts_yaml(login: &str, token: &str) -> String {
    let safe_user = login.replace(['\r', '\n', '"', '\''], "");
    let safe_tok = token.replace(['\r', '\n'], "");
    format!(
        "github.com:\n    git_protocol: https\n    users:\n        {safe_user}:\n            oauth_token: {safe_tok}\n    user: {safe_user}\n    oauth_token: {safe_tok}\n"
    )
}

pub(super) fn format_git_config(name: Option<&str>, email: Option<&str>) -> String {
    let mut out = String::new();
    if name.is_some() || email.is_some() {
        out.push_str("[user]\n");
        if let Some(n) = name {
            out.push_str(&format!("\tname = {}\n", n.replace(['\r', '\n'], "")));
        }
        if let Some(e) = email {
            out.push_str(&format!("\temail = {}\n", e.replace(['\r', '\n'], "")));
        }
    }
    out.push_str("[credential \"https://github.com\"]\n\thelper =\n\thelper = !/usr/local/bin/gh auth git-credential\n");
    out.push_str("[credential \"https://gist.github.com\"]\n\thelper =\n\thelper = !/usr/local/bin/gh auth git-credential\n");
    out
}
