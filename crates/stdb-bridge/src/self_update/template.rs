use super::{ApplyResult, Update, env_path, executable};
use crate::state_cli::read_template_state;
use cloudroom_selfhost_protocol::update::{
    CandidateFailureStage, CandidateOutcome, SemVer, Sha256Hex, TemplateName, UpdateOperation,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};

pub(super) fn run(update: &mut Update<'_>) -> ApplyResult<String> {
    if let Some(state) = read_template_state(&update.paths.template_state)?
        && let Some(CandidateOutcome::Promoted { request_id, .. }) = state.last_candidate
        && request_id == update.spec.id
    {
        prune_interrupted(update, &lxc_path(update)?)?;
        return Ok("Sandbox template was already promoted by this request".to_owned());
    }
    let source = update.stage.join("selfhost");
    if let Err(error) = update.clone_pinned_repo(&source) {
        update.runner.log(format_args!("{error}"));
        return Err(format!(
            "failed to fetch builder repository {}@{}",
            update.spec.repo,
            update.git_ref()
        ));
    }
    let core_version = build_and_promote(update, &source)?;
    let core = if core_version.is_empty() {
        "resolved"
    } else {
        &core_version
    };
    Ok(format!(
        "Sandbox template ready (builder={}, Core={core})",
        update.short_sha()
    ))
}

pub(super) fn rollback(update: &Update<'_>) -> ApplyResult<String> {
    let lxc = lxc_path(update)?;
    let state = read_template_state(&update.paths.template_state)?
        .ok_or_else(|| "no template-state.json exists to roll back".to_owned())?;
    if let Some(CandidateOutcome::RolledBack {
        request_id,
        restored_name,
        ..
    }) = state.last_candidate
        && request_id == update.spec.id
    {
        return Ok(format!(
            "Rolled back active sandbox template to {restored_name}"
        ));
    }
    let previous = state
        .pointer
        .previous()
        .ok_or_else(|| "no previous template generation recorded for rollback".to_owned())?;
    let name = previous.name().as_str();
    if !update
        .runner
        .quiet(update.runner.command(&lxc).args(["info", name]))
    {
        return Err(format!(
            "previous template container '{name}' no longer exists in LXD"
        ));
    }
    update
        .runner
        .run(
            update
                .state_command("rollback")
                .args(["--request-id", update.spec.id.as_str()]),
        )
        .map_err(|_| "template pointer rollback failed".to_owned())?;
    Ok(format!("Rolled back active sandbox template to {name}"))
}

pub(super) fn build_and_promote(update: &Update<'_>, source: &Path) -> ApplyResult<String> {
    let port = super::port("CLOUDROOM_BRIDGE_PORT", 9860)?;
    let lxc = lxc_path(update)?;
    let legacy = &update.conf.legacy_template_name;
    let legacy_exists = update
        .runner
        .quiet(update.runner.command(&lxc).args(["info", legacy]));
    if !update.paths.template_state.is_file() && legacy_exists {
        update
            .runner
            .run(update.state_command("seed-legacy").args(["--name", legacy]))?;
    }
    prune_interrupted(update, &lxc)?;
    let inputs = TemplateInputs::load(update)?;
    if inputs.pinned
        && let Some(state) = read_template_state(&update.paths.template_state)?
        && let Some(active) = state.pointer.active().generation()
        && active.builder_sha.as_str() == update.resolved_sha
        && active.core_version.as_str() == inputs.core_version
        && active.gpu == inputs.gpu
    {
        update.runner.log(format_args!(
            "The active sandbox template already matches this release."
        ));
        return Ok(inputs.core_version);
    }

    let short = &update.resolved_sha[..8];
    let stamp = update
        .runner
        .capture(update.runner.command("date").args(["-u", "+%Y%m%d%H%M%S"]))?;
    let candidate = Candidate {
        update,
        lxc: &lxc,
        legacy_exists,
        name: format!(
            "cloudroom-sandbox-{short}-{}-{}",
            stamp.trim(),
            process::id()
        ),
        canary: format!("room-canary-{short}-{}", process::id()),
    };
    if let Err(error) = candidate.build_and_verify(source, &inputs, port) {
        candidate.clean_up();
        return Err(error);
    }
    Ok(inputs.core_version)
}

fn lxc_path(update: &Update<'_>) -> ApplyResult<PathBuf> {
    let path = update
        .runner
        .find("lxc")
        .unwrap_or_else(|| PathBuf::from("/snap/bin/lxc"));
    if !executable(&path) {
        return Err("lxc (LXD) CLI not found".to_owned());
    }
    Ok(path)
}

#[derive(Deserialize)]
struct Instance {
    name: String,
    config: BTreeMap<String, String>,
}

fn prune_interrupted(update: &Update<'_>, lxc: &Path) -> ApplyResult<()> {
    let raw = update
        .runner
        .capture(
            update
                .runner
                .command(lxc)
                .args(["query", "/1.0/instances?recursion=1"]),
        )
        .map_err(|_| "could not identify interrupted template builds".to_owned())?;
    let instances: Vec<Instance> = serde_json::from_str(&raw)
        .map_err(|error| format!("could not identify interrupted template builds: {error}"))?;
    let state = read_template_state(&update.paths.template_state)?;
    for Instance { name, config } in instances {
        let name = name.as_str();
        let candidate = name.starts_with("cloudroom-sandbox-")
            && config
                .get("user.cloudroom.template.request")
                .is_some_and(|request| !request.is_empty());
        let canary = name.starts_with("room-canary-")
            && config
                .get("user.cloudroom.canary")
                .is_some_and(|tag| tag == "true");
        let keep = state.as_ref().is_some_and(|state| {
            name == state.pointer.active().name().as_str()
                || state
                    .pointer
                    .previous()
                    .is_some_and(|slot| name == slot.name().as_str())
        });
        if (candidate || canary) && !keep {
            TemplateName::new(name).map_err(|error| error.to_string())?;
            update
                .runner
                .run(update.runner.command(lxc).args(["delete", "--force", name]))
                .map_err(|_| format!("could not remove interrupted template instance {name}"))?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseInputs {
    builder: String,
    core_version: SemVer,
    core_archive_sha256: String,
    gpu: bool,
    image: String,
}

struct TemplateInputs {
    pinned: bool,
    core_version: String,
    archive_sha: String,
    gpu: bool,
    image: String,
}

impl TemplateInputs {
    fn load(update: &Update<'_>) -> ApplyResult<Self> {
        if matches!(update.spec.operation, UpdateOperation::InfraApply { .. })
            || env_path("CLOUDROOM_TRUSTED_SOURCE").is_some()
        {
            let input = match fs::read(update.paths.request_dir.join("template-release.json")) {
                Ok(data) => serde_json::from_slice::<ReleaseInputs>(&data)
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            }
            .map_err(|error| {
                update.runner.log(format_args!("{error}"));
                "could not read the pinned template inputs".to_owned()
            })?;
            if input.builder != *update.resolved_sha {
                update.runner.log(format_args!(
                    "template inputs do not match the staged release"
                ));
                return Err("could not read the pinned template inputs".to_owned());
            }
            if !input.core_archive_sha256.is_empty() {
                Sha256Hex::new(&input.core_archive_sha256).map_err(|error| error.to_string())?;
            }
            return Ok(Self {
                pinned: true,
                core_version: input.core_version.to_string(),
                archive_sha: input.core_archive_sha256,
                gpu: input.gpu,
                image: input.image,
            });
        }
        let (version, gpu) = match &update.spec.operation {
            UpdateOperation::Template {
                core_version, gpu, ..
            } => (core_version.as_ref(), *gpu),
            _ => (None, false),
        };
        Ok(Self {
            pinned: false,
            core_version: version.map_or_else(
                || update.conf.core_version_default.clone(),
                ToString::to_string,
            ),
            archive_sha: String::new(),
            gpu,
            image: update.conf.template_base_image.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    core_version: SemVer,
    core_sha256: Sha256Hex,
}

struct Candidate<'a, 'update> {
    update: &'a Update<'update>,
    lxc: &'a Path,
    legacy_exists: bool,
    name: String,
    canary: String,
}

impl Candidate<'_, '_> {
    fn build_and_verify(
        &self,
        source: &Path,
        inputs: &TemplateInputs,
        port: u16,
    ) -> ApplyResult<()> {
        let update = self.update;
        let runner = &update.runner;
        let builder = source.join("ops/sandbox/build-sandbox-template.sh");
        let fail_fetch = |reason| {
            self.record_failure(CandidateFailureStage::Fetch, reason, &inputs.core_version)
        };
        let fail_build = |reason| {
            self.record_failure(CandidateFailureStage::Build, reason, &inputs.core_version)
        };
        if !builder.is_file() {
            return Err(fail_fetch(format!(
                "missing ops/sandbox/build-sandbox-template.sh in {}",
                update.short_sha()
            )));
        }

        let core = if inputs.core_version.is_empty() {
            "latest"
        } else {
            &inputs.core_version
        };
        runner.log(format_args!(
            "Building staged candidate template '{}' (builder={}, core={core}, gpu={})...",
            self.name,
            update.short_sha(),
            u8::from(inputs.gpu)
        ));
        let meta_file = update.stage.join("template-meta.json");
        let mut build = runner.command("bash");
        build
            .arg(builder)
            .args([
                "--backend",
                "lxd",
                "--name",
                &self.name,
                "--profile",
                &update.conf.sandbox_profile,
                "--builder-sha",
                update.resolved_sha,
                "--request-id",
                update.spec.id.as_str(),
            ])
            .arg("--meta-out")
            .arg(&meta_file);
        for (flag, value) in [
            ("--core-version", &inputs.core_version),
            ("--core-archive-sha256", &inputs.archive_sha),
            ("--image", &inputs.image),
            ("--core-bin", &update.conf.template_core_bin),
            ("--core-install-dir", &update.conf.template_core_install_dir),
        ] {
            if !value.is_empty() {
                build.args([flag, value]);
            }
        }
        if inputs.gpu {
            build.arg("--gpu");
        }
        runner.run(&mut build).map_err(|_| {
            fail_build(format!(
                "build-sandbox-template.sh failed for {}",
                self.name
            ))
        })?;
        let data = fs::read(&meta_file).map_err(|_| {
            fail_build("builder did not produce template provenance metadata".to_owned())
        })?;
        let meta: Metadata = serde_json::from_slice(&data).map_err(|_| {
            fail_build("template metadata missing coreVersion/coreSha256".to_owned())
        })?;

        let port = port.to_string();
        let env_file = update.stage.join("canary-core.env");
        self.launch(&env_file, &port).map_err(|error| {
            self.record_failure(
                CandidateFailureStage::CanaryLaunch,
                error,
                meta.core_version.as_str(),
            )
        })?;

        let mut promote = update.state_command("verify-promote");
        promote
            .args([
                "--request-id",
                update.spec.id.as_str(),
                "--name",
                &self.name,
                "--builder-sha",
                update.resolved_sha,
                "--core-version",
                meta.core_version.as_str(),
                "--core-sha256",
                meta.core_sha256.as_str(),
                "--canary-name",
                &self.canary,
                "--callback-port",
                &port,
            ])
            .arg("--lxc")
            .arg(self.lxc)
            .arg("--token-file")
            .arg(env_file);
        if inputs.gpu {
            promote.arg("--gpu");
        }
        if !inputs.core_version.is_empty() {
            promote.args(["--requested-core-version", &inputs.core_version]);
        }
        self.add_legacy(&mut promote);
        runner.run(&mut promote).map_err(|_| {
            format!(
                "candidate {} failed verification or promotion; see status",
                self.name
            )
        })?;
        runner.log(format_args!(
            "Template promotion complete: active={} (builder={}, core={})",
            self.name,
            update.short_sha(),
            meta.core_version
        ));
        Ok(())
    }

    fn launch(&self, env_file: &Path, port: &str) -> ApplyResult<()> {
        let runner = &self.update.runner;
        runner.log(format_args!(
            "Launching ephemeral canary '{}' from '{}'...",
            self.canary, self.name
        ));
        runner
            .run(runner.command(self.lxc).args([
                "copy",
                &self.name,
                &self.canary,
                "--instance-only",
                "--ephemeral",
                "--profile",
                &self.update.conf.sandbox_profile,
                "-c",
                "user.cloudroom.canary=true",
            ]))
            .map_err(|_| format!("failed to clone canary from {}", self.name))?;
        runner
            .run(runner.command(self.lxc).args([
                "config",
                "set",
                &self.canary,
                "security.privileged=false",
                "security.nesting=true",
                "user.cloudroom.canary=true",
            ]))
            .map_err(|_| "failed to configure canary container".to_owned())?;
        let callback = format!("tcp:127.0.0.1:{port}");
        let mut proxy = runner.command(self.lxc);
        proxy
            .args([
                "config",
                "device",
                "add",
                &self.canary,
                "core-callback",
                "proxy",
                "bind=instance",
                &format!("listen={callback}"),
                &format!("connect={callback}"),
            ])
            .stdout(Stdio::null())
            .stderr(runner.output()?);
        if !proxy.status().is_ok_and(|status| status.success()) {
            return Err("failed to attach the Core callback proxy".to_owned());
        }

        let mut token = [0; 32];
        SystemRandom::new()
            .fill(&mut token)
            .map_err(|_| "failed to generate canary token".to_owned())?;
        let token = hex::encode(token);
        let short = &self.update.resolved_sha[..8];
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(env_file)
            .map_err(|error| format!("creating canary core.env: {error}"))?;
        writeln!(
            file,
            "CLOUDROOM_TOKEN={token}\nCLOUDROOM_LISTEN=127.0.0.1:9840\nCLOUDROOM_STORE=canary_{short}\nCLOUDROOM_STATE_DIR=/var/lib/cloudroom/history\nCLOUDROOM_ACCOUNT_HOME=/home/cloudroom-agent\nCLOUDROOM_API_URL=http://127.0.0.1:{port}/api/core\nCLOUDROOM_LOCAL_HISTORY=1"
        ).map_err(|error| format!("writing canary core.env: {error}"))?;
        runner
            .run(
                runner
                    .command(self.lxc)
                    .args(["file", "push"])
                    .arg(env_file)
                    .args([
                        &format!("{}/etc/cloudroom/core.env", self.canary),
                        "--mode",
                        "0640",
                        "--uid",
                        "0",
                        "--gid",
                        "0",
                    ]),
            )
            .map_err(|_| "failed to push core.env into canary".to_owned())?;
        runner
            .run(runner.command(self.lxc).args(["start", &self.canary]))
            .map_err(|_| "failed to start canary container".to_owned())
    }

    fn add_legacy(&self, command: &mut Command) {
        if self.legacy_exists {
            command.args(["--seed-legacy", &self.update.conf.legacy_template_name]);
        }
    }

    fn record_failure(
        &self,
        stage: CandidateFailureStage,
        reason: String,
        core_version: &str,
    ) -> String {
        let update = self.update;
        self.clean_up();
        update.runner.log(format_args!(
            "TEMPLATE UPDATE FAILED [stage={}]: {reason}",
            stage.as_str()
        ));
        let mut command = update.state_command("record-failure");
        command.args([
            "--request-id",
            update.spec.id.as_str(),
            "--candidate-name",
            &self.name,
            "--builder-sha",
            update.resolved_sha,
            "--stage",
            stage.as_str(),
            "--reason",
            &reason,
        ]);
        if !core_version.is_empty() {
            command.args(["--core-version", core_version]);
        }
        self.add_legacy(&mut command);
        let _ = update.runner.run(&mut command);
        format!("template update failed at {}: {reason}", stage.as_str())
    }

    fn clean_up(&self) {
        let update = self.update;
        let delete = |name| {
            update.runner.quiet(
                update
                    .runner
                    .command(self.lxc)
                    .args(["delete", "--force", name]),
            )
        };
        delete(&self.canary);
        if let Ok(state) = read_template_state(&update.paths.template_state)
            && !state.is_some_and(|state| state.active_template_name().as_str() == self.name)
        {
            delete(&self.name);
        }
    }
}
