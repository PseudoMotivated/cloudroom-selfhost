mod artifacts;
pub mod auto_update;
mod conf;
mod gui;
mod infra;
mod runner;
mod template;
mod transaction;

pub use auto_update::run_check_release;

use cloudroom_host_state::{now_ms, open_regular_read_nofollow, write_json_atomic};
use cloudroom_selfhost_protocol::time::unix_ms_to_iso8601;
use cloudroom_selfhost_protocol::update::{
    GitRepo, NonEmptyText, RequestId, UpdateOperation, UpdateOperationKind, UpdateResult,
    UpdateResultStatus, UpdateSpec,
};
use conf::Config;
use runner::{Runner, Stage, env_path, env_value, open_output};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use transaction::{JournalKind, Transaction, parent, remove};

const DEFAULT_REPO: &str = "PseudoMotivated/cloudroom-selfhost";
const OPT_DIR: &str = "/opt/cloudroom";
const SPEC_MAX_BYTES: u64 = 16 * 1024;

type ApplyResult<T> = Result<T, String>;

pub fn run_self_update_apply(_args: &[String]) -> Result<(), String> {
    let conf = Config::load(Path::new(&env_value(
        "CLOUDROOM_SELFUPDATE_CONF",
        "/etc/cloudroom-selfhost/self-update.conf",
    )))?;
    let paths = Paths::load();
    if !paths.spec.exists()
        && !paths.spec.is_symlink()
        && !paths.journal(JournalKind::Artifacts).exists()
        && !paths.journal(JournalKind::Gui).exists()
        && !paths.journal(JournalKind::Infra).exists()
    {
        return Ok(());
    }

    fs::create_dir_all(parent(&paths.lock)).map_err(|error| error.to_string())?;
    fs::create_dir_all(&paths.request_dir).map_err(|error| error.to_string())?;
    let lock = open_output(&paths.lock)?;
    lock.lock()
        .map_err(|error| format!("locking {}: {error}", paths.lock.display()))?;

    let previous = read_result(&paths.result);
    let mut runner = None;
    if let Some((transaction, journal)) = paths.read_transaction()? {
        let log = runner.insert(Runner::new(&paths.log, true)?);
        if committed(previous.as_ref(), &transaction.id) {
            transaction.finish(log, &journal, true)?;
        } else {
            transaction.rollback(log, &journal)?;
        }
    }

    let Some(snapshot) = snapshot(&paths.spec)? else {
        return Ok(());
    };
    let spec = match validate_spec(&snapshot, &conf) {
        Ok(spec) => spec,
        Err(error) => {
            let id = serde_json::from_slice::<serde_json::Value>(&snapshot)
                .ok()
                .and_then(|value| RequestId::new(value["id"].as_str()?).ok())
                .unwrap_or_else(|| RequestId::new("invalid-spec").expect("valid fallback id"));
            let _ = write_result(
                &paths.result,
                id,
                None,
                "",
                UpdateResultStatus::Error,
                &error,
            );
            return Err(error);
        }
    };
    if previous
        .as_ref()
        .is_some_and(|result| result["id"] == spec.id.as_str())
    {
        let _ = remove(&paths.spec);
        return Ok(());
    }

    let mut runner = match runner {
        Some(runner) => runner,
        None => Runner::new(&paths.log, false)?,
    };
    runner.log(format_args!(
        "=== cloudroom-selfupdate: id={} source={} repo={} ref={} ===",
        spec.id,
        spec.operation.kind().as_str(),
        spec.repo,
        spec.operation
            .git_ref()
            .map_or("<none>", |value| value.as_str()),
    ));
    let mut resolved_sha = String::new();
    let result = Stage::new().and_then(|stage| {
        let mut update = Update {
            conf: &conf,
            paths: &paths,
            runner: &mut runner,
            spec: &spec,
            stage: &stage.0,
            resolved_sha: &mut resolved_sha,
        };
        match spec.operation {
            UpdateOperation::Ci { .. } | UpdateOperation::Release { .. } => {
                artifacts::run(&mut update)
            }
            UpdateOperation::Gui { .. } => gui::run(&mut update),
            UpdateOperation::Template { .. } => template::run(&mut update),
            UpdateOperation::TemplateRollback => template::rollback(&update),
            UpdateOperation::InfraPlan { .. } | UpdateOperation::InfraApply { .. } => {
                infra::run(&mut update)
            }
        }
    });

    let result = match result {
        Ok(message) => {
            match write_result(
                &paths.result,
                spec.id.clone(),
                Some(&spec),
                &resolved_sha,
                UpdateResultStatus::Ok,
                &message,
            ) {
                Ok(written) => {
                    if let Err(error) = auto_update::reconcile_after_apply(&paths, &written) {
                        runner.log(format_args!("WARN: {error}"));
                    }
                }
                Err(error) => {
                    if !committed(read_result(&paths.result).as_ref(), &spec.id)
                        && let Some((transaction, journal)) = paths.read_transaction()?
                    {
                        transaction.rollback(&runner, &journal)?;
                    }
                    return Err(error);
                }
            }
            if let Some((transaction, journal)) = paths.read_transaction()? {
                transaction.finish(&runner, &journal, true)?;
            }
            let _ = remove(&paths.spec);
            Ok(())
        }
        Err(mut error) => {
            if let Some((transaction, journal)) = paths.read_transaction()?
                && let Err(rollback_error) = transaction.rollback(&runner, &journal)
            {
                let cause = error.strip_suffix("; rolled back").unwrap_or(&error);
                error = format!("{cause}. {rollback_error}");
            }
            runner.log(format_args!("ERROR: {error}"));
            match write_result(
                &paths.result,
                spec.id.clone(),
                Some(&spec),
                &resolved_sha,
                UpdateResultStatus::Error,
                &error,
            ) {
                Ok(written) => {
                    if let Err(reconcile_error) =
                        auto_update::reconcile_after_apply(&paths, &written)
                    {
                        runner.log(format_args!("WARN: {reconcile_error}"));
                    }
                }
                Err(write_error) => {
                    runner.log(format_args!("ERROR: {write_error}"));
                }
            }
            let _ = remove(&paths.spec);
            Err(error)
        }
    };
    result.and(runner.finish())
}

fn validate_spec(data: &[u8], conf: &Config) -> ApplyResult<UpdateSpec> {
    let spec: UpdateSpec =
        serde_json::from_slice(data).map_err(|error| format!("invalid spec.json: {error}"))?;
    spec.ensure_repo_allowed(&conf.allowed_repos)
        .map_err(|error| error.to_string())?;
    Ok(spec)
}

fn snapshot(path: &Path) -> ApplyResult<Option<Vec<u8>>> {
    let Some(file) = open_regular_read_nofollow(path)? else {
        return Ok(None);
    };
    let mut snapshot = Vec::new();
    file.take(SPEC_MAX_BYTES + 1)
        .read_to_end(&mut snapshot)
        .map_err(|error| error.to_string())?;
    if snapshot.len() as u64 > SPEC_MAX_BYTES {
        return Err("update spec exceeds 16 KiB".to_owned());
    }
    Ok(Some(snapshot))
}

fn read_result(path: &Path) -> Option<serde_json::Value> {
    fs::read(path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
}

fn committed(result: Option<&serde_json::Value>, id: &RequestId) -> bool {
    result.is_some_and(|result| result["id"] == id.as_str() && result["status"] == "ok")
}

fn write_result(
    path: &Path,
    id: RequestId,
    spec: Option<&UpdateSpec>,
    sha: &str,
    status: UpdateResultStatus,
    message: &str,
) -> ApplyResult<UpdateResult> {
    let text = |value: &str| NonEmptyText::new(value).map_err(|error| error.to_string());
    let result = UpdateResult {
        id,
        status,
        source: spec.map_or(UpdateOperationKind::Ci, |spec| spec.operation.kind()),
        git_ref: spec.and_then(|spec| spec.operation.git_ref().cloned()),
        repo: spec.map_or_else(
            || GitRepo::new(DEFAULT_REPO).expect("default repository is valid"),
            |spec| spec.repo.clone(),
        ),
        sha: (!sha.is_empty()).then(|| text(sha)).transpose()?,
        message: text(message)?,
        finished_at: text(&unix_ms_to_iso8601(now_ms()))?,
    };
    write_json_atomic(path, &result, 0o644)?;
    Ok(result)
}

struct Paths {
    request_dir: PathBuf,
    spec: PathBuf,
    result: PathBuf,
    template_state: PathBuf,
    auto_update_state: PathBuf,
    log: PathBuf,
    lock: PathBuf,
}

impl Paths {
    fn load() -> Self {
        let request_dir = PathBuf::from(env_value(
            "CLOUDROOM_UPDATE_REQ_DIR",
            "/var/lib/cloudroom-selfupdate",
        ));
        Self {
            spec: env_path("CLOUDROOM_TRUSTED_SPEC")
                .unwrap_or_else(|| request_dir.join("inbox/spec.json")),
            result: request_dir.join("result.json"),
            template_state: env_path("CLOUDROOM_TEMPLATE_STATE_FILE")
                .unwrap_or_else(|| request_dir.join("template-state.json")),
            auto_update_state: request_dir.join("auto-update-state.json"),
            log: request_dir.join("status.log"),
            lock: PathBuf::from(env_value(
                "CLOUDROOM_UPDATE_LOCK_FILE",
                "/run/cloudroom-selfupdate.lock",
            )),
            request_dir,
        }
    }

    fn journal(&self, kind: JournalKind) -> PathBuf {
        self.request_dir.join(match kind {
            JournalKind::Artifacts => ".apply-artifacts.json",
            JournalKind::Gui => ".apply-gui.json",
            JournalKind::Infra => ".apply-infra.json",
        })
    }

    fn read_transaction(&self) -> ApplyResult<Option<(Transaction, PathBuf)>> {
        for kind in [JournalKind::Artifacts, JournalKind::Gui, JournalKind::Infra] {
            let path = self.journal(kind);
            match fs::read(&path) {
                Ok(raw) => {
                    let transaction = serde_json::from_slice(&raw).map_err(|error| {
                        format!("invalid updater transaction {}: {error}", path.display())
                    })?;
                    return Ok(Some((transaction, path)));
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(format!("reading {}: {error}", path.display())),
            }
        }
        Ok(None)
    }
}

struct Update<'a> {
    conf: &'a Config,
    paths: &'a Paths,
    runner: &'a mut Runner,
    spec: &'a UpdateSpec,
    stage: &'a Path,
    resolved_sha: &'a mut String,
}

impl Update<'_> {
    fn git_ref(&self) -> &str {
        self.spec
            .operation
            .git_ref()
            .map_or("", |value| value.as_str())
    }

    fn short_sha(&self) -> &str {
        self.resolved_sha
            .char_indices()
            .nth(12)
            .map_or(self.resolved_sha, |(i, _)| &self.resolved_sha[..i])
    }
}
