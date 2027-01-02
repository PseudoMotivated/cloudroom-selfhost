use super::runner::{Runner, executable, port};
use super::transaction::{
    Original, Swap, TransactionKind, remove, sibling, sync_file, sync_parent,
};
use super::{ApplyResult, OPT_DIR, Update};
use cloudroom_selfhost_protocol::constants::DEFAULT_BRIDGE_PORT;
use cloudroom_selfhost_protocol::update::{GitSha, Sha256Hex, UpdateOperation};
use ring::digest::{Context, SHA256};
use serde::Deserialize;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

const BRIDGE: &str = "cloudroom-stdb-bridge";
const UPDATER: &str = "cloudroom-self-update-apply";
const WASM: &str = "cloudroom_stdb_module.wasm";
const RELEASE_BRIDGE: &str = "cloudroom-stdb-bridge-linux-x86_64";
const RELEASE_UPDATER: &str = "cloudroom-self-update-apply-linux-x86_64";
const OPS_ARCHIVE: &str = "cloudroom-selfhost-ops.tar.gz";
const HELPERS: [(&str, &str); 4] = [
    ("host/action-graph.sh", "/usr/local/bin/cloudroom-action-graph"),
    (
        "migrate/consolidate-to-stdb.sh",
        "/usr/local/bin/cloudroom-consolidate",
    ),
    (
        "host/gui-caller-proof.mjs",
        "/usr/local/lib/cloudroom-selfhost/gui-caller-proof.mjs",
    ),
    (
        "host/tailnet-gui-proxy.mjs",
        "/usr/local/lib/cloudroom-selfhost/tailnet-gui-proxy.mjs",
    ),
];

struct CoreArtifacts {
    bridge: PathBuf,
    updater: PathBuf,
    wasm: PathBuf,
}

pub(super) fn run(update: &mut Update<'_>) -> ApplyResult<String> {
    let gh = update
        .runner
        .find("gh")
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin/gh"));
    if !executable(&gh) {
        return Err("gh CLI not found".to_owned());
    }
    if !executable(spacetime(update.runner).get_program().as_ref()) {
        return Err("spacetime CLI not found".to_owned());
    }

    let artifacts = if matches!(update.spec.operation, UpdateOperation::Ci { .. }) {
        download_ci(update, &gh)?
    } else {
        download_release(update, &gh)?
    };
    if !nonempty(&artifacts.bridge) {
        return Err("bridge binary missing in downloaded artifacts".to_owned());
    }
    if !nonempty(&artifacts.updater) {
        return Err("updater binary missing in downloaded artifacts".to_owned());
    }
    if !nonempty(&artifacts.wasm) {
        return Err("WASM module missing in downloaded artifacts".to_owned());
    }

    let port = port("CLOUDROOM_BRIDGE_PORT", DEFAULT_BRIDGE_PORT)?;
    let mut swaps = vec![
        prepare(
            update.runner,
            &artifacts.bridge,
            Path::new(OPT_DIR).join(BRIDGE),
            "755",
            true,
        )?,
        prepare(
            update.runner,
            &artifacts.updater,
            Path::new(OPT_DIR).join(UPDATER),
            "755",
            true,
        )?,
        prepare(
            update.runner,
            &artifacts.wasm,
            Path::new(OPT_DIR).join(WASM),
            "644",
            true,
        )?,
    ];
    let core_count = swaps.len();
    let mut proxy_changed = false;
    for (name, destination) in HELPERS {
        let source = update.stage.join("ops").join(name);
        let destination = PathBuf::from(destination);
        if nonempty(&source) {
            if name.ends_with("tailnet-gui-proxy.mjs") || name.ends_with("gui-caller-proof.mjs") {
                let changed = hash(&destination).ok().as_deref() != Some(&hash(&source)?);
                if !changed {
                    continue;
                }
                proxy_changed = true;
            }
            swaps.push(prepare(update.runner, &source, destination, "755", false)?);
        }
    }
    let transaction = update.start_transaction(
        TransactionKind::Artifacts {
            database: update.conf.stdb_db.clone(),
            proxy_changed,
            core_count,
        },
        swaps,
    )?;
    for swap in &transaction.swaps[..core_count] {
        swap.activate()?;
    }

    update
        .runner
        .log(format_args!("Restarting spacetimedb.service..."));
    restart_spacetime(update.runner).map_err(|error| format!("{error}; rolled back"))?;
    update.runner.log(format_args!(
        "Publishing SpacetimeDB module '{}'...",
        update.conf.stdb_db
    ));
    publish(
        update.runner,
        &update.conf.stdb_db,
        &Path::new(OPT_DIR).join(WASM),
    )
    .map_err(|_| "spacetime publish failed; rolled back".to_owned())?;
    update
        .runner
        .log(format_args!("Restarting cloudroom-bridge.service..."));
    update
        .runner
        .restart("cloudroom-bridge.service")
        .map_err(|_| "bridge failed to restart; rolled back".to_owned())?;
    if !update
        .runner
        .healthy(&format!("http://127.0.0.1:{port}/health"), 15, bridge_ready)
    {
        return Err("bridge health check failed after update; rolled back".to_owned());
    }
    for swap in &transaction.swaps[core_count..] {
        swap.activate()?;
    }
    if proxy_changed {
        update.runner.restart("cloudroom-tailnet-proxy.service")?;
        update.runner.log(format_args!(
            "Updated tailnet proxy helpers and restarted cloudroom-tailnet-proxy.service"
        ));
    }
    let revision = format!(
        "{}:{} @ {}",
        update.spec.operation.kind().as_str(),
        update.git_ref(),
        update.resolved_sha
    );
    update
        .runner
        .log(format_args!("Update complete ({revision})"));
    Ok(format!(
        "Updated bridge, updater, and SpacetimeDB module ({revision})"
    ))
}

fn spacetime(runner: &Runner) -> Command {
    let installed = Path::new("/opt/cloudroom/spacetimedb/spacetimedb-cli");
    if executable(installed) {
        let mut command = runner.command(installed);
        command.args(["--config-path", "/var/lib/cloudroom-release-owner/cli.toml"]);
        command
    } else {
        runner.command(
            runner
                .find("spacetime")
                .unwrap_or_else(|| PathBuf::from("/root/.local/bin/spacetime")),
        )
    }
}

const SPACETIME_PING: &str = "http://127.0.0.1:3000/v1/ping";

fn restart_spacetime(runner: &Runner) -> ApplyResult<()> {
    runner
        .restart("spacetimedb.service")
        .map_err(|_| "SpacetimeDB failed to restart".to_owned())?;
    if !runner.healthy(SPACETIME_PING, 15, |_| true) {
        return Err("SpacetimeDB health check failed after restart".to_owned());
    }
    Ok(())
}

pub(super) fn restore_module(runner: &Runner, database: &str, wasm: &Path) -> ApplyResult<()> {
    if !runner.quiet(
        runner
            .command("curl")
            .args(["-fsS", "--max-time", "2", SPACETIME_PING]),
    ) {
        restart_spacetime(runner)?;
    }
    publish(runner, database, wasm)
}

fn bridge_ready(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .is_ok_and(|health| health["stdbOk"] == true && health["degraded"] != true)
}

fn publish(runner: &Runner, database: &str, wasm: &Path) -> ApplyResult<()> {
    runner.run(
        spacetime(runner)
            .args(["publish", "--server", "http://127.0.0.1:3000", "-y", "-b"])
            .arg(wasm)
            .arg("--")
            .arg(database),
    )
}

fn prepare(
    runner: &Runner,
    source: &Path,
    live: PathBuf,
    mode: &str,
    keep_backup: bool,
) -> ApplyResult<Swap> {
    let replacement = sibling(&live, ".new");
    let suffix = if keep_backup {
        ".prev"
    } else {
        ".selfupdate-prev"
    };
    let swap = Swap::new(
        live.clone(),
        sibling(&live, suffix),
        replacement.clone(),
        keep_backup,
    )?;
    if swap.original == Original::Directory {
        return Err(format!("expected a file at {}", live.display()));
    }
    remove(&replacement)?;
    runner.run(
        runner
            .command("install")
            .args(["-m", mode, "-o", "root", "-g", "root", "--"])
            .arg(source)
            .arg(&replacement),
    )?;
    sync_file(&replacement)?;
    sync_parent(&replacement)?;
    Ok(swap)
}

#[derive(Deserialize)]
struct CiRun {
    #[serde(rename = "databaseId")]
    id: u64,
    #[serde(rename = "headSha")]
    sha: GitSha,
}

fn download_ci(update: &mut Update<'_>, gh: &Path) -> ApplyResult<CoreArtifacts> {
    let repo = update.spec.repo.as_str();
    let raw = update.runner.capture(update.runner.command(gh).args([
        "run",
        "list",
        "--repo",
        repo,
        "--workflow",
        "ci.yml",
        "--branch",
        update.git_ref(),
        "--status",
        "success",
        "--limit",
        "1",
        "--json",
        "databaseId,headSha",
    ]))?;
    let runs: Vec<CiRun> = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    let run = runs
        .first()
        .ok_or_else(|| format!("no passing CI run found for {repo}@{}", update.git_ref()))?;
    *update.resolved_sha = run.sha.to_string();
    let run_id = run.id.to_string();
    update.runner.log(format_args!(
        "Downloading CI artifact from run {run_id} ({})...",
        update.short_sha()
    ));
    let directory = update.stage.join("art");
    update.runner.run(
        update
            .runner
            .command(gh)
            .args([
                "run",
                "download",
                &run_id,
                "--repo",
                repo,
                "--name",
                "cloudroom-selfhost-linux-x86_64",
                "--dir",
            ])
            .arg(&directory),
    )?;

    let bridge = find_artifact(&directory, "release/cloudroom-stdb-bridge")?;
    let updater = find_artifact(&directory, "release/cloudroom-self-update-apply")?;
    let wasm = find_artifact(
        &directory,
        "wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm",
    )?;

    let helpers = update.stage.join("ops");
    fs::create_dir(&helpers).map_err(|error| format!("creating {}: {error}", helpers.display()))?;
    for (name, _) in HELPERS {
        let target = helpers.join(name);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("creating {}: {error}", parent.display()))?;
        }
        let output = File::create(&target)
            .map_err(|error| format!("creating {}: {error}", target.display()))?;
        let endpoint = format!(
            "repos/{repo}/contents/ops/{name}?ref={}",
            update.resolved_sha
        );
        let mut command = update.runner.command(gh);
        command
            .args([
                "api",
                &endpoint,
                "-H",
                "Accept: application/vnd.github.raw+json",
            ])
            .stdout(output)
            .stderr(update.runner.output()?);
        if !command.status().is_ok_and(|status| status.success()) {
            remove(&target)?;
        }
    }

    Ok(CoreArtifacts {
        bridge,
        updater,
        wasm,
    })
}

fn find_artifact(directory: &Path, relative: &str) -> ApplyResult<PathBuf> {
    let expected = directory.join(relative);
    if expected.is_file() {
        return Ok(expected);
    }
    Err(format!("missing artifact {}", expected.display()))
}

fn download_release(update: &mut Update<'_>, gh: &Path) -> ApplyResult<CoreArtifacts> {
    let repo = update.spec.repo.as_str();
    let reference = update.git_ref();
    update.runner.log(format_args!(
        "Downloading GitHub Release {reference} from {repo}..."
    ));
    let directory = update.stage.join("rel");
    let tag = if reference == "latest" {
        let resolved = update.runner.capture(update.runner.command(gh).args([
            "release", "view", "--repo", repo, "--json", "tagName", "-q", ".tagName",
        ]))?;
        let resolved = resolved.trim_end_matches('\n');
        if resolved.is_empty() {
            return Err(format!("could not resolve latest release for {repo}"));
        }
        resolved.to_owned()
    } else {
        reference.to_owned()
    };
    update.runner.run(
        update
            .runner
            .command(gh)
            .args(["release", "download", "--repo", repo, "--dir"])
            .arg(&directory)
            .args(["--", &tag]),
    )?;
    *update.resolved_sha = tag;

    let path = directory.join("SHA256SUMS.txt");
    if !nonempty(&path) {
        return Err("release does not include SHA256SUMS.txt".to_owned());
    }
    let sums = fs::read_to_string(&path)
        .map_err(|error| format!("reading {}: {error}", path.display()))?;
    verify(&directory, &sums, RELEASE_BRIDGE)?;
    verify(&directory, &sums, RELEASE_UPDATER)?;
    verify(&directory, &sums, WASM)?;
    let ops = directory.join(OPS_ARCHIVE);
    if ops.is_file() {
        verify(&directory, &sums, OPS_ARCHIVE)?;
        update.runner.run(
            update
                .runner
                .command("tar")
                .arg("-xzf")
                .arg(ops)
                .arg("-C")
                .arg(update.stage)
                .arg("--no-same-owner"),
        )?;
    }
    Ok(CoreArtifacts {
        bridge: directory.join(RELEASE_BRIDGE),
        updater: directory.join(RELEASE_UPDATER),
        wasm: directory.join(WASM),
    })
}

fn verify(directory: &Path, sums: &str, asset: &str) -> ApplyResult<()> {
    let mut matching = sums.lines().filter_map(|line| {
        let mut fields = line.split_ascii_whitespace();
        let digest = fields.next()?;
        (fields.next()? == asset && fields.next().is_none()).then_some(digest)
    });
    let missing = || format!("missing or ambiguous checksum for {asset}");
    let expected = Sha256Hex::new(matching.next().ok_or_else(missing)?).map_err(|_| missing())?;
    if matching.next().is_some() {
        return Err(missing());
    }
    let actual = hash(&directory.join(asset))
        .map_err(|_| format!("checksum verification failed for {asset}"))?;
    if actual != expected.as_str() {
        return Err(format!("checksum verification failed for {asset}"));
    }
    Ok(())
}

fn hash(path: &Path) -> ApplyResult<String> {
    let digest = || -> std::io::Result<String> {
        let mut buffer = [0; 65536];
        let mut reader = BufReader::new(File::open(path)?);
        let mut context = Context::new(&SHA256);
        loop {
            let count = reader.read(&mut buffer)?;
            if count == 0 {
                return Ok(hex::encode(context.finish().as_ref()));
            }
            context.update(&buffer[..count]);
        }
    };
    digest().map_err(|error| format!("hashing {}: {error}", path.display()))
}

fn nonempty(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}
