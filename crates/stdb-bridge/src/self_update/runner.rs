use super::{ApplyResult, O_NOFOLLOW, O_NONBLOCK, Update};
use cloudroom_selfhost_protocol::update::GitSha;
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

pub(super) fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(super) fn env_value(name: &str, default: &str) -> String {
    env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

pub(super) fn port(name: &str, default: u16) -> ApplyResult<u16> {
    env_value(name, &default.to_string())
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| format!("{name} must be a port number between 1 and 65535"))
}

pub(super) fn open_output(path: &Path) -> ApplyResult<File> {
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

pub(super) struct Stage(pub(super) PathBuf);

impl Stage {
    pub(super) fn new() -> ApplyResult<Self> {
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

pub(super) struct Runner {
    path: OsString,
    pipe: Option<PipeWriter>,
    tee: Option<JoinHandle<io::Result<()>>>,
}

impl Runner {
    pub(super) fn new(log: &Path, append: bool) -> ApplyResult<Self> {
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

    pub(super) fn command(&self, program: impl AsRef<OsStr>) -> Command {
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

    pub(super) fn find(&self, program: &str) -> Option<PathBuf> {
        env::split_paths(&self.path)
            .map(|path| path.join(program))
            .find(|path| executable(path))
    }

    pub(super) fn prepend_path(&mut self, path: PathBuf) -> ApplyResult<()> {
        let paths = std::iter::once(path).chain(env::split_paths(&self.path));
        self.path = env::join_paths(paths).map_err(|error| error.to_string())?;
        Ok(())
    }

    pub(super) fn output(&self) -> ApplyResult<Stdio> {
        self.pipe
            .as_ref()
            .expect("log is open")
            .try_clone()
            .map(Stdio::from)
            .map_err(|error| error.to_string())
    }

    pub(super) fn log(&self, message: std::fmt::Arguments<'_>) {
        if let Some(mut pipe) = self.pipe.as_ref() {
            let _ = writeln!(pipe, "{message}");
        }
    }

    pub(super) fn run(&self, command: &mut Command) -> ApplyResult<()> {
        let status = command
            .stdout(self.output()?)
            .stderr(self.output()?)
            .status()
            .map_err(|error| command_error(command, error))?;
        command_status(status)
    }

    pub(super) fn capture(&self, command: &mut Command) -> ApplyResult<String> {
        let output = command
            .stdout(Stdio::piped())
            .stderr(self.output()?)
            .output()
            .map_err(|error| command_error(command, error))?;
        command_status(output.status)?;
        String::from_utf8(output.stdout).map_err(|error| error.to_string())
    }

    pub(super) fn quiet(&self, command: &mut Command) -> bool {
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    pub(super) fn restart(&self, service: &str) -> ApplyResult<()> {
        self.run(self.command("systemctl").args(["restart", service]))
    }

    pub(super) fn healthy(&self, url: &str, seconds: u64, accept: impl Fn(&[u8]) -> bool) -> bool {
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

    pub(super) fn finish(&mut self) -> ApplyResult<()> {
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

pub(super) fn executable(path: &Path) -> bool {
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

impl Update<'_> {
    pub(super) fn clone_pinned_repo(&mut self, destination: &Path) -> ApplyResult<()> {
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

    pub(super) fn state_command(&self, subcommand: &str) -> Command {
        let mut command = self.runner.command("/proc/self/exe");
        command
            .args(["state", subcommand, "--state"])
            .arg(&self.paths.template_state);
        command
    }
}
