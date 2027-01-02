use super::conf::Config;
use super::runner::{Stage, env_value, executable, open_output};
use super::{ApplyResult, Paths, read_result, snapshot};
use cloudroom_host_state::{now_iso8601, now_ms, read_regular_string_nofollow, write_json_atomic};
use cloudroom_selfhost_protocol::update::{
    AutoUpdateState, GitRef, GitRepo, NonEmptyText, PendingAutoUpdate, RequestId, UpdateOperation,
    UpdateResult, UpdateSpec,
};
use serde::Deserialize;
use std::fs::{self, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};

const AUTO_UPDATE_STATE_MAX_BYTES: usize = 256 * 1024;
const LATEST_FILE_MAX_BYTES: usize = 256;

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

enum LatestRelease {
    NotModified,
    NoneAvailable,
    Release {
        tag: GitRef,
        etag: Option<NonEmptyText>,
    },
}

pub fn run_check_release(_args: &[String]) -> Result<(), String> {
    let conf = Config::load(Path::new(&env_value(
        "CLOUDROOM_SELFUPDATE_CONF",
        "/etc/cloudroom-selfhost/self-update.conf",
    )))?;
    if !conf.auto_update {
        return Ok(());
    }
    let repo = resolve_repo(&conf)?;
    let paths = Paths::load();
    fs::create_dir_all(super::transaction::parent(&paths.lock))
        .map_err(|error| error.to_string())?;
    fs::create_dir_all(&paths.request_dir).map_err(|error| error.to_string())?;
    let lock = open_output(&paths.lock)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(error)) => {
            return Err(format!("locking {}: {error}", paths.lock.display()));
        }
    }

    let mut state = load_state(&paths.auto_update_state, &repo)?;
    let previous = read_result(&paths.result);
    let mut dirty = false;
    if let Some(result) = previous
        .as_ref()
        .and_then(|value| serde_json::from_value::<UpdateResult>(value.clone()).ok())
        && state.reconcile_result(&result)
    {
        dirty = true;
    }

    if spec_is_pending(&paths.spec, previous.as_ref())? {
        if dirty {
            write_json_atomic(&paths.auto_update_state, &state, 0o644)?;
        }
        return Ok(());
    }

    let latest = if !conf.local_release_dir.is_empty() {
        check_local_release(Path::new(&conf.local_release_dir))?
    } else {
        check_github_release(&repo, state.etag.as_ref().map(NonEmptyText::as_str))?
    };

    state.last_checked_at = Some(now_iso8601());
    match latest {
        LatestRelease::NotModified => {}
        LatestRelease::NoneAvailable => {
            write_json_atomic(&paths.auto_update_state, &state, 0o644)?;
            return Ok(());
        }
        LatestRelease::Release { tag, etag } => {
            state.latest_seen_tag = Some(tag);
            if etag.is_some() {
                state.etag = etag;
            }
        }
    }

    let Some(tag) = state.latest_seen_tag.clone() else {
        write_json_atomic(&paths.auto_update_state, &state, 0o644)?;
        return Ok(());
    };
    if !state.should_queue(&tag) {
        write_json_atomic(&paths.auto_update_state, &state, 0o644)?;
        return Ok(());
    }

    let request_id = RequestId::new(format!("auto-{}-{}", now_ms() / 1000, process::id()))
        .map_err(|error| error.to_string())?;
    let spec = UpdateSpec {
        id: request_id.clone(),
        repo,
        operation: UpdateOperation::InfraApply {
            git_ref: tag.clone(),
        },
    };
    state.pending = Some(PendingAutoUpdate {
        request_id,
        tag,
        queued_at: now_iso8601(),
    });
    write_json_atomic(&paths.auto_update_state, &state, 0o644)?;
    write_json_atomic(&paths.spec, &spec, 0o644)?;
    Ok(())
}

pub(super) fn reconcile_after_apply(paths: &Paths, result: &UpdateResult) -> ApplyResult<()> {
    let Some(raw) =
        read_regular_string_nofollow(&paths.auto_update_state, AUTO_UPDATE_STATE_MAX_BYTES)?
    else {
        return Ok(());
    };
    let mut state: AutoUpdateState = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "invalid auto-update state in {}: {error}",
            paths.auto_update_state.display()
        )
    })?;
    if state.reconcile_result(result) {
        write_json_atomic(&paths.auto_update_state, &state, 0o644)?;
    }
    Ok(())
}

pub fn read_auto_update_state(path: &Path) -> Result<Option<AutoUpdateState>, String> {
    let Some(raw) = read_regular_string_nofollow(path, AUTO_UPDATE_STATE_MAX_BYTES)? else {
        return Ok(None);
    };
    let parsed: AutoUpdateState = serde_json::from_str(&raw)
        .map_err(|error| format!("invalid auto-update state in {}: {error}", path.display()))?;
    Ok(Some(parsed))
}

fn resolve_repo(conf: &Config) -> ApplyResult<GitRepo> {
    if let Some(repo) = &conf.auto_update_repo {
        if !conf.allowed_repos.contains(repo) {
            return Err(format!("AUTO_UPDATE_REPO '{repo}' is not in ALLOWED_REPOS"));
        }
        return Ok(repo.clone());
    }
    conf.allowed_repos
        .first()
        .cloned()
        .ok_or_else(|| "ALLOWED_REPOS is empty".to_owned())
}

fn load_state(path: &Path, repo: &GitRepo) -> ApplyResult<AutoUpdateState> {
    match read_auto_update_state(path)? {
        Some(state) if state.repo == *repo => Ok(state),
        _ => Ok(AutoUpdateState::new(repo.clone())),
    }
}

fn spec_is_pending(spec_path: &Path, previous: Option<&serde_json::Value>) -> ApplyResult<bool> {
    let Some(raw) = snapshot(spec_path)? else {
        return Ok(false);
    };
    let Ok(spec) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return Ok(true);
    };
    let Some(spec_id) = spec["id"].as_str() else {
        return Ok(true);
    };
    Ok(!previous.is_some_and(|result| result["id"] == spec_id))
}

fn check_local_release(dir: &Path) -> ApplyResult<LatestRelease> {
    let marker = dir.join("LATEST");
    let Some(raw) = read_regular_string_nofollow(&marker, LATEST_FILE_MAX_BYTES)? else {
        return Ok(LatestRelease::NoneAvailable);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(LatestRelease::NoneAvailable);
    }
    let tag = GitRef::new(trimmed).map_err(|error| error.to_string())?;
    Ok(LatestRelease::Release { tag, etag: None })
}

fn check_github_release(repo: &GitRepo, etag: Option<&str>) -> ApplyResult<LatestRelease> {
    let stage = Stage::new()?;
    let headers_path = stage.0.join("headers.txt");
    let body_path = stage.0.join("body.json");
    let token = gh_token();

    let mut curl = Command::new("curl");
    curl.args([
        "-sS",
        "--max-time",
        "20",
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        "X-GitHub-Api-Version: 2022-11-28",
        "-H",
        "User-Agent: cloudroom-self-update",
        "-D",
    ])
    .arg(&headers_path)
    .arg("-o")
    .arg(&body_path)
    .args(["-w", "%{http_code}"]);
    if let Some(etag) = etag {
        curl.args(["-H", &format!("If-None-Match: {etag}")]);
    }
    if token.is_some() {
        curl.args(["--config", "-"]).stdin(Stdio::piped());
    } else {
        curl.stdin(Stdio::null());
    }
    curl.arg(format!(
        "https://api.github.com/repos/{repo}/releases/latest"
    ))
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = curl
        .spawn()
        .map_err(|error| format!("running curl for latest release: {error}"))?;
    if let Some(token) = token
        && let Some(mut stdin) = child.stdin.take()
    {
        writeln!(stdin, "header = \"Authorization: Bearer {token}\"")
            .map_err(|error| format!("writing curl auth config: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("waiting for curl: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("fetching latest release failed: {}", stderr.trim()));
    }
    let status = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    match status.as_str() {
        "304" => Ok(LatestRelease::NotModified),
        "404" => Ok(LatestRelease::NoneAvailable),
        "200" => {
            let body = fs::read_to_string(&body_path)
                .map_err(|error| format!("reading release response: {error}"))?;
            let release: GithubRelease = serde_json::from_str(&body)
                .map_err(|error| format!("parsing release response: {error}"))?;
            if release.draft || release.prerelease {
                return Ok(LatestRelease::NoneAvailable);
            }
            let tag = GitRef::new(release.tag_name).map_err(|error| error.to_string())?;
            let headers = fs::read_to_string(&headers_path).unwrap_or_default();
            let next_etag = extract_etag(&headers);
            Ok(LatestRelease::Release {
                tag,
                etag: next_etag,
            })
        }
        other => Err(format!(
            "unexpected HTTP status {other} fetching latest release for {repo}"
        )),
    }
}

fn extract_etag(headers: &str) -> Option<NonEmptyText> {
    headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("etag")
            .then(|| NonEmptyText::new(value.trim()).ok())
            .flatten()
    })
}

fn gh_token() -> Option<String> {
    let gh = find_in_path("gh")?;
    let output = Command::new(gh)
        .env("HOME", env_value("HOME", "/root"))
        .env(
            "GH_CONFIG_DIR",
            env_value("GH_CONFIG_DIR", "/root/.config/gh"),
        )
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!token.is_empty() && !token.contains(['\r', '\n', '"'])).then_some(token)
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let search = [
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ]
    .into_iter()
    .chain(std::env::split_paths(&path));
    search
        .map(|dir| dir.join(program))
        .find(|candidate| executable(candidate))
}
