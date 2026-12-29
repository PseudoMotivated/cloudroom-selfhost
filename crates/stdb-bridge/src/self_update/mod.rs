mod artifacts;
mod conf;
mod gui;
mod infra;
mod template;

use crate::state_cli::write_json_atomic;
use crate::stdb_client::{now_ms, unix_ms_to_iso8601};
use cloudroom_selfhost_protocol::update::{
    GitRepo, GitSha, NonEmptyText, RequestId, UpdateOperation, UpdateOperationKind, UpdateResult,
    UpdateResultStatus, UpdateSpec,
};
use conf::Config;
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, PipeWriter, Read, Seek, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;

const DEFAULT_REPO: &str = "PseudoMotivated/cloudroom-selfhost";
const OPT_DIR: &str = "/opt/cloudroom";
const O_NONBLOCK: i32 = 0o4000;
#[cfg(not(target_arch = "aarch64"))]
const O_NOFOLLOW: i32 = 0o400000;
#[cfg(target_arch = "aarch64")]
const O_NOFOLLOW: i32 = 0o100000;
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
        && !paths.journal(false).exists()
        && !paths.journal(true).exists()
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
            if let Err(error) = write_result(
                &paths.result,
                spec.id.clone(),
                Some(&spec),
                &resolved_sha,
                UpdateResultStatus::Ok,
                &message,
            ) {
                if !committed(read_result(&paths.result).as_ref(), &spec.id)
                    && let Some((transaction, journal)) = paths.read_transaction()?
                {
                    transaction.rollback(&runner, &journal)?;
                }
                return Err(error);
            }
            if let Some((transaction, journal)) = paths.read_transaction()? {
                transaction.finish(&runner, &journal, true)?;
            }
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
            if let Err(write_error) = write_result(
                &paths.result,
                spec.id.clone(),
                Some(&spec),
                &resolved_sha,
                UpdateResultStatus::Error,
                &error,
            ) {
                runner.log(format_args!("ERROR: {write_error}"));
            }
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
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("opening update spec {}: {error}", path.display())),
    };
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("update spec must be a regular file".to_owned());
    }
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
) -> ApplyResult<()> {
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
    write_json_atomic(path, &result, 0o644)
}

struct Paths {
    request_dir: PathBuf,
    spec: PathBuf,
    result: PathBuf,
    template_state: PathBuf,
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
            log: request_dir.join("status.log"),
            lock: PathBuf::from(env_value(
                "CLOUDROOM_UPDATE_LOCK_FILE",
                "/run/cloudroom-selfupdate.lock",
            )),
            request_dir,
        }
    }

    fn journal(&self, artifacts: bool) -> PathBuf {
        self.request_dir.join(if artifacts {
            ".apply-artifacts.json"
        } else {
            ".apply-gui.json"
        })
    }

    fn read_transaction(&self) -> ApplyResult<Option<(Transaction, PathBuf)>> {
        for artifacts in [true, false] {
            let path = self.journal(artifacts);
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

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn env_value(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn port(name: &str, default: u16) -> ApplyResult<u16> {
    env_value(name, &default.to_string())
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| format!("{name} must be a port number between 1 and 65535"))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn open_output(path: &Path) -> ApplyResult<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o644)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("opening {}: {error}", path.display()))?;
    if !file
        .metadata()
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err(format!("{} must be a regular file", path.display()));
    }
    Ok(file)
}

struct Stage(PathBuf);

impl Stage {
    fn new() -> ApplyResult<Self> {
        let path = env::temp_dir().join(format!("cloudroom-selfupdate-{}", Uuid::new_v4()));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|error| format!("creating staging directory {}: {error}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Runner {
    path: OsString,
    pipe: Option<PipeWriter>,
    tee: Option<JoinHandle<io::Result<()>>>,
}

impl Runner {
    fn new(log: &Path, append: bool) -> ApplyResult<Self> {
        let mut file = open_output(log)?;
        if append {
            file.seek(io::SeekFrom::End(0))
                .map_err(|error| format!("seeking {}: {error}", log.display()))?;
        } else {
            file.set_len(0)
                .map_err(|error| format!("truncating {}: {error}", log.display()))?;
        }
        let (mut reader, writer) = io::pipe().map_err(|error| error.to_string())?;
        let tee = thread::spawn(move || {
            let mut buffer = [0; 8192];
            let mut console = io::stdout().lock();
            loop {
                let size = reader.read(&mut buffer)?;
                if size == 0 {
                    return file.flush();
                }
                file.write_all(&buffer[..size])?;
                let _ = console
                    .write_all(&buffer[..size])
                    .and_then(|()| console.flush());
            }
        });
        let mut path = OsString::from("/snap/bin:/usr/local/bin:/usr/bin:/bin:");
        path.push(env::var_os("PATH").unwrap_or_default());
        Ok(Self {
            path,
            pipe: Some(writer),
            tee: Some(tee),
        })
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env("PATH", &self.path)
            .env("HOME", env_value("HOME", "/root"))
            .env(
                "GH_CONFIG_DIR",
                env_value("GH_CONFIG_DIR", "/root/.config/gh"),
            );
        command
    }

    fn find(&self, program: &str) -> Option<PathBuf> {
        env::split_paths(&self.path)
            .map(|path| path.join(program))
            .find(|path| executable(path))
    }

    fn output(&self) -> ApplyResult<Stdio> {
        self.pipe
            .as_ref()
            .expect("log is open")
            .try_clone()
            .map(Stdio::from)
            .map_err(|error| error.to_string())
    }

    fn log(&self, message: std::fmt::Arguments<'_>) {
        if let Some(mut pipe) = self.pipe.as_ref() {
            let _ = writeln!(pipe, "{message}");
        }
    }

    fn run(&self, command: &mut Command) -> ApplyResult<()> {
        let status = command
            .stdout(self.output()?)
            .stderr(self.output()?)
            .status()
            .map_err(|error| command_error(command, error))?;
        command_status(status)
    }

    fn capture(&self, command: &mut Command) -> ApplyResult<String> {
        let output = command
            .stdout(Stdio::piped())
            .stderr(self.output()?)
            .output()
            .map_err(|error| command_error(command, error))?;
        command_status(output.status)?;
        String::from_utf8(output.stdout).map_err(|error| error.to_string())
    }

    fn quiet(&self, command: &mut Command) -> bool {
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn restart(&self, service: &str) -> ApplyResult<()> {
        self.run(self.command("systemctl").args(["restart", service]))
    }

    fn healthy(&self, url: &str, seconds: u64, accept: impl Fn(&[u8]) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let timeout = format!("{:.3}", remaining.as_secs_f64().clamp(0.001, 5.0));
            let mut probe = self.command("curl");
            probe
                .args(["-fsS", "--max-time", &timeout, url])
                .stderr(Stdio::null());
            if probe
                .output()
                .is_ok_and(|output| output.status.success() && accept(&output.stdout))
            {
                return true;
            }
            thread::sleep(
                Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    fn finish(&mut self) -> ApplyResult<()> {
        self.pipe.take();
        if let Some(tee) = self.tee.take() {
            tee.join()
                .map_err(|_| "status log thread failed".to_owned())?
                .map_err(|error| format!("writing status.log: {error}"))?;
        }
        Ok(())
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn command_error(command: &Command, error: io::Error) -> String {
    let code = match error.kind() {
        ErrorKind::NotFound => 127,
        ErrorKind::PermissionDenied => 126,
        _ => 1,
    };
    format!(
        "self-update failed (exit {code}): {}: {error}",
        command.get_program().to_string_lossy()
    )
}

fn command_status(status: ExitStatus) -> ApplyResult<()> {
    use std::os::unix::process::ExitStatusExt;
    if status.success() {
        Ok(())
    } else {
        let code = status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
        Err(format!("self-update failed (exit {code})"))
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

    fn clone_pinned_repo(&mut self, destination: &Path) -> ApplyResult<()> {
        let git = self
            .runner
            .find("git")
            .unwrap_or_else(|| PathBuf::from("/usr/bin/git"));
        if !executable(&git) {
            return Err("git not found".to_owned());
        }
        if let Some(trusted) = env_path("CLOUDROOM_TRUSTED_SOURCE") {
            let sha = GitSha::new(self.git_ref()).map_err(|error| error.to_string())?;
            if sha.as_str() != self.git_ref() {
                return Err("trusted source requires a lowercase commit SHA".to_owned());
            }
            self.runner.run(
                self.runner
                    .command("cp")
                    .args(["-a", "--"])
                    .arg(trusted)
                    .arg(destination),
            )?;
            *self.resolved_sha = sha.to_string();
            return Ok(());
        }
        let origin = if self.conf.local_selfhost_repo.is_empty() {
            format!("https://github.com/{}.git", self.spec.repo)
        } else {
            if !Path::new(&self.conf.local_selfhost_repo)
                .join(".git")
                .is_dir()
            {
                return Err("configured local selfhost repository has no .git directory".to_owned());
            }
            self.conf.local_selfhost_repo.clone()
        };
        self.runner.log(format_args!(
            "Fetching {}@{}...",
            self.spec.repo,
            self.git_ref()
        ));
        self.runner.run(
            self.runner
                .command(&git)
                .args(["init", "-q"])
                .arg(destination),
        )?;
        let command = || {
            let mut command = self.runner.command(&git);
            command.arg("-C").arg(destination);
            command
        };
        self.runner.run(command().args([
            "fetch",
            "--no-tags",
            "--depth=1",
            "--",
            &origin,
            self.git_ref(),
        ]))?;
        self.runner
            .run(command().args(["checkout", "--detach", "FETCH_HEAD"]))?;
        let head = self.runner.capture(command().args(["rev-parse", "HEAD"]))?;
        *self.resolved_sha = GitSha::new(head)
            .map_err(|error| {
                format!(
                    "could not resolve commit SHA for {}: {error}",
                    self.git_ref()
                )
            })?
            .to_string();
        Ok(())
    }

    fn state_command(&self, subcommand: &str) -> Command {
        let mut command = self.runner.command("/proc/self/exe");
        command
            .args(["state", subcommand, "--state"])
            .arg(&self.paths.template_state);
        command
    }

    fn start_transaction(
        &self,
        kind: TransactionKind,
        swaps: Vec<Swap>,
    ) -> ApplyResult<Transaction> {
        let transaction = Transaction {
            id: self.spec.id.clone(),
            kind,
            swaps,
        };
        for swap in &transaction.swaps {
            swap.back_up(self.runner)?;
        }
        let artifacts = matches!(transaction.kind, TransactionKind::Artifacts { .. });
        write_json_atomic(&self.paths.journal(artifacts), &transaction, 0o600)?;
        Ok(transaction)
    }
}

#[derive(Serialize, Deserialize)]
enum TransactionKind {
    Artifacts {
        database: String,
        proxy_changed: bool,
    },
    Gui {
        release: PathBuf,
    },
}

#[derive(Serialize, Deserialize)]
struct Transaction {
    id: RequestId,
    kind: TransactionKind,
    swaps: Vec<Swap>,
}

impl Transaction {
    fn rollback(&self, runner: &Runner, journal: &Path) -> ApplyResult<()> {
        let mut errors = Vec::new();
        match self.kind {
            TransactionKind::Artifacts { .. } => {
                runner.log(format_args!("Rolling back to previous bridge + WASM..."))
            }
            TransactionKind::Gui { .. } => runner.log(format_args!("Restoring previous GUI...")),
        }
        for swap in self.swaps.iter().rev() {
            if let Err(error) = swap.restore(runner) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            match &self.kind {
                TransactionKind::Artifacts {
                    database,
                    proxy_changed,
                } => {
                    let wasm = Path::new(OPT_DIR).join("cloudroom_stdb_module.wasm");
                    if wasm.is_file()
                        && let Err(error) = artifacts::restore_module(runner, database, &wasm)
                    {
                        errors.push(error);
                    }
                    if let Err(error) = runner.restart("cloudroom-bridge.service") {
                        errors.push(error);
                    }
                    if *proxy_changed
                        && let Err(error) = runner.restart("cloudroom-tailnet-proxy.service")
                    {
                        errors.push(error);
                    }
                }
                TransactionKind::Gui { .. } => {
                    if let Err(error) = runner.restart("cloudroom-gui.service") {
                        errors.push(error);
                    }
                }
            }
        }
        if errors.is_empty() {
            self.finish(runner, journal, false)
        } else {
            Err(format!("rollback incomplete: {}", errors.join(", ")))
        }
    }

    fn finish(&self, runner: &Runner, journal: &Path, committed: bool) -> ApplyResult<()> {
        remove(journal)?;
        sync_parent(journal)?;
        for swap in &self.swaps {
            if let Err(error) = remove(&swap.replacement) {
                runner.log(format_args!("ERROR: {error}"));
            }
            if (!committed || !swap.keep_backup)
                && let Err(error) = remove(&swap.backup)
            {
                runner.log(format_args!("ERROR: {error}"));
            }
        }
        if !committed
            && let TransactionKind::Gui { release } = &self.kind
            && let Err(error) = remove(release)
        {
            runner.log(format_args!("ERROR: {error}"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Original {
    Absent,
    File,
    Directory,
}

#[derive(Serialize, Deserialize)]
struct Swap {
    live: PathBuf,
    backup: PathBuf,
    replacement: PathBuf,
    original: Original,
    keep_backup: bool,
}

impl Swap {
    fn new(
        live: PathBuf,
        backup: PathBuf,
        replacement: PathBuf,
        keep_backup: bool,
    ) -> ApplyResult<Self> {
        let original = match fs::symlink_metadata(&live) {
            Ok(metadata) if metadata.is_dir() => Original::Directory,
            Ok(_) => Original::File,
            Err(error) if error.kind() == ErrorKind::NotFound => Original::Absent,
            Err(error) => return Err(format!("inspecting {}: {error}", live.display())),
        };
        Ok(Self {
            live,
            backup,
            replacement,
            original,
            keep_backup,
        })
    }

    fn back_up(&self, runner: &Runner) -> ApplyResult<()> {
        remove(&self.backup)?;
        if self.original == Original::File {
            runner.run(
                runner
                    .command("cp")
                    .args(["-aT", "--"])
                    .arg(&self.live)
                    .arg(&self.backup),
            )?;
            if !self.backup.is_symlink() {
                sync_file(&self.backup)?;
            }
            sync_parent(&self.backup)?;
        }
        Ok(())
    }

    fn activate(&self) -> ApplyResult<()> {
        if self.original == Original::Directory {
            rename(&self.live, &self.backup)?;
        }
        rename(&self.replacement, &self.live)
    }

    fn restore(&self, runner: &Runner) -> ApplyResult<()> {
        match self.original {
            Original::Absent => remove(&self.live)?,
            Original::File => {
                remove(&self.replacement)?;
                runner.run(
                    runner
                        .command("cp")
                        .args(["-aT", "--"])
                        .arg(&self.backup)
                        .arg(&self.replacement),
                )?;
                if !self.replacement.is_symlink() {
                    sync_file(&self.replacement)?;
                }
                rename(&self.replacement, &self.live)?;
            }
            Original::Directory => {
                if self.backup.is_dir() {
                    remove(&self.live)?;
                    rename(&self.backup, &self.live)?;
                } else if !fs::symlink_metadata(&self.live).is_ok_and(|metadata| metadata.is_dir())
                {
                    return Err(format!("missing backup for {}", self.live.display()));
                }
            }
        }
        sync_parent(&self.live)
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

fn remove(path: &Path) -> ApplyResult<()> {
    let result = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("removing {}: {error}", path.display())),
    }
}

fn rename(from: &Path, to: &Path) -> ApplyResult<()> {
    fs::rename(from, to)
        .map_err(|error| format!("renaming {} to {}: {error}", from.display(), to.display()))?;
    sync_parent(to)
}

fn sync_file(path: &Path) -> ApplyResult<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("syncing {}: {error}", path.display()))
}

fn sync_parent(path: &Path) -> ApplyResult<()> {
    sync_file(parent(path))
}
