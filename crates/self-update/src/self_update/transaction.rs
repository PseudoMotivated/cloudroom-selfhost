use super::runner::Runner;
use super::{ApplyResult, OPT_DIR, Update, artifacts};
use cloudroom_host_state::write_json_atomic;
use cloudroom_selfhost_protocol::update::RequestId;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(super) enum JournalKind {
    Artifacts,
    Gui,
    Infra,
}

impl Update<'_> {
    pub(super) fn start_transaction(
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
        let journal = match transaction.kind {
            TransactionKind::Artifacts { .. } => JournalKind::Artifacts,
            TransactionKind::Gui { .. } => JournalKind::Gui,
            TransactionKind::Infra { .. } => JournalKind::Infra,
        };
        write_json_atomic(&self.paths.journal(journal), &transaction, 0o600)?;
        Ok(transaction)
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum TransactionKind {
    Artifacts {
        database: String,
        proxy_changed: bool,
        core_count: usize,
    },
    Gui {
        release: PathBuf,
    },
    Infra {
        database: String,
        restart_gui: bool,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) struct Transaction {
    pub(super) id: RequestId,
    kind: TransactionKind,
    pub(super) swaps: Vec<Swap>,
}

impl Transaction {
    pub(super) fn rollback(&self, runner: &Runner, journal: &Path) -> ApplyResult<()> {
        let mut errors = Vec::new();
        match self.kind {
            TransactionKind::Artifacts { .. } => runner.log(format_args!(
                "Rolling back to previous bridge + updater + WASM..."
            )),
            TransactionKind::Gui { .. } => runner.log(format_args!("Restoring previous GUI...")),
            TransactionKind::Infra { .. } => runner.log(format_args!(
                "Rolling back failed release convergence to previous verified release..."
            )),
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
                    ..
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
                TransactionKind::Infra {
                    database,
                    restart_gui,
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
                    if *restart_gui {
                        if let Err(error) = runner.restart("cloudroom-gui.service") {
                            errors.push(error);
                        }
                        if let Err(error) = runner.restart("cloudroom-tailnet-proxy.service") {
                            errors.push(error);
                        }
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

    pub(super) fn finish(
        &self,
        runner: &Runner,
        journal: &Path,
        committed: bool,
    ) -> ApplyResult<()> {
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
pub(super) enum Original {
    Absent,
    File,
    Directory,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Swap {
    live: PathBuf,
    backup: PathBuf,
    replacement: PathBuf,
    pub(super) original: Original,
    keep_backup: bool,
}

impl Swap {
    pub(super) fn new(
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

    pub(super) fn activate(&self) -> ApplyResult<()> {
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

pub(super) fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

pub(super) fn remove(path: &Path) -> ApplyResult<()> {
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

pub(super) fn rename(from: &Path, to: &Path) -> ApplyResult<()> {
    fs::rename(from, to)
        .map_err(|error| format!("renaming {} to {}: {error}", from.display(), to.display()))?;
    sync_parent(to)
}

pub(super) fn sync_file(path: &Path) -> ApplyResult<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("syncing {}: {error}", path.display()))
}

pub(super) fn sync_parent(path: &Path) -> ApplyResult<()> {
    sync_file(parent(path))
}

pub(super) fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}
