use super::runner::{Runner, env_value, executable, port};
use super::transaction::{Swap, TransactionKind, remove, rename, sibling, sync_parent};
use super::{ApplyResult, Update};
use cloudroom_selfhost_protocol::constants::DEFAULT_GUI_PORT;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

fn prepare_upstream(
    runner: &Runner,
    git: &Path,
    selfhost: &Path,
    upstream: &Path,
) -> ApplyResult<()> {
    let git_upstream = || {
        let mut command = runner.command(git);
        command.arg("-C").arg(upstream);
        command
    };
    if upstream.join(".git").is_dir() {
        runner.log(format_args!(
            "Updating cached upstream checkout in {}...",
            upstream.display()
        ));
        runner.run(git_upstream().args(["fetch", "--depth=1", "origin", "main"]))?;
        runner.run(git_upstream().args(["reset", "--hard", "FETCH_HEAD"]))?;
        runner.run(git_upstream().args([
            "clean",
            "-fdx",
            "-e",
            "gui/node_modules",
            "-e",
            "gui/.turbo",
        ]))?;
    } else {
        runner.log(format_args!(
            "Cloning upstream Cloudroom into {}...",
            upstream.display()
        ));
        let repo = env_value(
            "CLOUDROOM_UPSTREAM_REPO",
            "https://github.com/davidondrej/cloudroom.git",
        );
        runner.run(
            runner
                .command(git)
                .args(["clone", "--depth=1", "--branch", "main", "--", &repo])
                .arg(upstream),
        )?;
    }

    let patcher = selfhost.join("ops/release/ui-patches.sh");
    if executable(&patcher) {
        runner.log(format_args!(
            "Applying bootstrap + UI patches via ops/release/ui-patches.sh..."
        ));
        runner.run(runner.command("bash").arg(patcher).arg("apply").arg(upstream))?;
    } else {
        runner.log(format_args!(
            "Applying patches/gui-selfhost-bootstrap.patch..."
        ));
        runner.run(
            git_upstream()
                .args(["apply", "--3way"])
                .arg(selfhost.join("patches/gui-selfhost-bootstrap.patch")),
        )?;
        for patch in ui_patches(selfhost)? {
            runner.log(format_args!(
                "Applying UI patch {}...",
                patch.file_name().unwrap_or_default().to_string_lossy()
            ));
            runner.run(git_upstream().args(["apply", "--3way"]).arg(patch))?;
        }
    }
    Ok(())
}

fn build_and_stage_gui(
    runner: &Runner,
    pnpm: &Path,
    upstream: &Path,
    gui: &Path,
) -> ApplyResult<PathBuf> {
    let build = || -> Command {
        let mut command = runner.command(pnpm);
        command.current_dir(upstream.join("gui"));
        command
    };
    runner.log(format_args!("Building headless GUI + room-runtime..."));
    runner.run(build().args(["install", "--frozen-lockfile"]))?;
    runner.run(build().args([
        "exec",
        "turbo",
        "run",
        "build",
        "--filter=@cloudroom/bundled-plugins",
        "--filter=@cloudroom/plugin-sdk",
        "--filter=@cloudroom/app",
        "--filter=@cloudroom/server",
        "--filter=@cloudroom/host-daemon",
        "--concurrency=2",
    ]))?;
    runner.run(build().args(["--filter", "room-runtime", "run", "build"]))?;

    let new = sibling(gui, ".new");
    remove(&new)?;
    runner.run(
        build()
            .args(["--filter", "room-runtime", "deploy", "--legacy", "--prod"])
            .arg(&new),
    )?;
    for name in ["node", "stdb-plugin"] {
        let existing = gui.join(name);
        if existing.is_dir() {
            runner.run(
                runner
                    .command("cp")
                    .args(["-a", "--"])
                    .arg(existing)
                    .arg(new.join(name)),
            )?;
        }
    }
    runner.run(runner.command("chmod").args(["-R", "a+rX", "--"]).arg(&new))?;
    Ok(new)
}

pub(super) fn run(update: &mut Update<'_>) -> ApplyResult<String> {
    let port = port("CLOUDROOM_GUI_PORT", DEFAULT_GUI_PORT)?;
    let gui = PathBuf::from(env_value("CLOUDROOM_GUI_DIR", "/opt/cloudroom-gui"));
    let cache = PathBuf::from(env_value(
        "CLOUDROOM_GUI_CACHE_DIR",
        "/var/cache/cloudroom-gui-build",
    ));
    if executable(&gui.join("node/bin/node")) {
        update.runner.prepend_path(gui.join("node/bin"))?;
    }
    let git = update
        .runner
        .find("git")
        .unwrap_or_else(|| PathBuf::from("/usr/bin/git"));
    if !executable(&git) {
        return Err("git not found".to_owned());
    }
    let node = update
        .runner
        .find("node")
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin/node"));
    if !executable(&node) {
        return Err("node not found".to_owned());
    }
    let pnpm = update
        .runner
        .find("pnpm")
        .ok_or_else(|| "pnpm not found".to_owned())?;

    let selfhost = update.stage.join("selfhost");
    let upstream = cache.join("upstream");
    fs::create_dir_all(&cache).map_err(|error| format!("creating {}: {error}", cache.display()))?;
    update.clone_pinned_repo(&selfhost)?;
    prepare_upstream(update.runner, &git, &selfhost, &upstream)?;
    let new = build_and_stage_gui(update.runner, &pnpm, &upstream, &gui)?;

    let release = sibling(
        &gui,
        &format!(".build-{}-{}", update.short_sha(), process::id()),
    );
    let link = sibling(&gui, &format!(".link-{}", process::id()));
    let swap = Swap::new(gui.clone(), sibling(&gui, ".prev"), link.clone(), false)?;
    let transaction = update.start_transaction(
        TransactionKind::Gui {
            release: release.clone(),
        },
        vec![swap],
    )?;
    remove(&link)?;
    rename(&new, &release)?;
    symlink(&release, &link).map_err(|error| format!("creating {}: {error}", link.display()))?;
    sync_parent(&link)?;
    transaction.swaps[0]
        .activate()
        .map_err(|_| "could not switch GUI release; rolled back".to_owned())?;

    let runner = &update.runner;
    runner.log(format_args!("Restarting cloudroom-gui.service..."));
    runner
        .restart("cloudroom-gui.service")
        .map_err(|_| "GUI service failed to restart; rolled back".to_owned())?;
    if !runner.healthy(&format!("http://127.0.0.1:{port}/"), 20, |_| true) {
        return Err("cloudroom-gui health check failed after update; rolled back".to_owned());
    }
    let revision = format!("gui:{} @ {}", update.git_ref(), update.resolved_sha);
    runner.log(format_args!("GUI update complete ({revision})"));
    Ok(format!("Updated /opt/cloudroom-gui ({revision})"))
}

fn ui_patches(repo: &Path) -> ApplyResult<Vec<PathBuf>> {
    let directory = repo.join("patches/ui");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("reading {}: {error}", directory.display())),
    };
    let mut patches = Vec::new();
    for entry in entries {
        let path = entry.map_err(|error| error.to_string())?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "patch")
            && !path
                .file_name()
                .unwrap_or_default()
                .as_encoded_bytes()
                .starts_with(b".")
        {
            patches.push(path);
        }
    }
    patches.sort();
    Ok(patches)
}
