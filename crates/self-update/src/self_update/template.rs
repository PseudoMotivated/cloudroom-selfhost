use super::runner::{env_path, port};
use super::{ApplyResult, Update};
use crate::state_cli::{
    FailureParams, canary::VerifyPromoteParams, canary::verify_promote, lxd_runtime,
    record_failure, rollback as rollback_state,
};
use cloudroom_host_state::{now_template_stamp, random_hex_32, read_template_state};
use cloudroom_lxc_driver::{CreateCanaryOptions, InstanceConfig, LxcSandboxDriver, SandboxState};
use cloudroom_selfhost_protocol::constants::{
    CANARY_PREFIX, DEFAULT_BRIDGE_PORT, DEFAULT_CORE_PORT, LEGACY_TEMPLATE_NAME,
};
use cloudroom_selfhost_protocol::update::{
    CandidateFailureStage, CandidateOutcome, SemVer, Sha256Hex, TemplateName, UpdateOperation,
};
use serde::Deserialize;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process;
use tokio::runtime::Runtime;

pub(super) fn run(update: &mut Update<'_>) -> ApplyResult<String> {
    if let Some(state) = read_template_state(&update.paths.template_state)?
        && let Some(CandidateOutcome::Promoted { request_id, .. }) = state.last_candidate
        && request_id == update.spec.id
    {
        let (runtime, driver) = lxd_runtime(None)?;
        runtime.block_on(prune_interrupted(update, &driver))?;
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
    let (runtime, driver) = lxd_runtime(None)?;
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
    let name = previous.name.as_str();
    if runtime
        .block_on(driver.status(name))
        .map_err(|error| error.to_string())?
        == SandboxState::Missing
    {
        return Err(format!(
            "previous template container '{name}' no longer exists in LXD"
        ));
    }
    let output = rollback_state(&update.paths.template_state, update.spec.id.as_str())
        .map_err(|error| {
            update.runner.log(format_args!("{error}"));
            "template pointer rollback failed".to_owned()
        })?;
    update.runner.log(format_args!("{output}"));
    Ok(format!("Rolled back active sandbox template to {name}"))
}

pub(super) fn build_and_promote(update: &Update<'_>, source: &Path) -> ApplyResult<String> {
    let port = port("CLOUDROOM_BRIDGE_PORT", DEFAULT_BRIDGE_PORT)?;
    let (runtime, driver) = lxd_runtime(None)?;
    runtime.block_on(prune_interrupted(update, &driver))?;
    let inputs = TemplateInputs::load(update)?;
    if inputs.pinned
        && let Some(state) = read_template_state(&update.paths.template_state)?
    {
        let active = state.pointer.active();
        if active.builder_sha.as_str() == update.resolved_sha
            && active.core_version.as_str() == inputs.core_version
            && active.gpu == inputs.gpu
        {
            update.runner.log(format_args!(
                "The active sandbox template already matches this release."
            ));
            return Ok(inputs.core_version);
        }
    }

    let short = &update.resolved_sha[..8];
    let stamp = now_template_stamp();
    let candidate = Candidate {
        update,
        runtime: &runtime,
        driver: &driver,
        name: format!("{LEGACY_TEMPLATE_NAME}-{short}-{stamp}-{}", process::id()),
        canary: format!("{CANARY_PREFIX}{short}-{}", process::id()),
    };
    if let Err(error) = candidate.build_and_verify(source, &inputs, port) {
        candidate.clean_up();
        return Err(error);
    }
    Ok(inputs.core_version)
}

async fn prune_interrupted(update: &Update<'_>, driver: &LxcSandboxDriver) -> ApplyResult<()> {
    let candidate_prefix = format!("{LEGACY_TEMPLATE_NAME}-");
    let instances = driver
        .list_with_config()
        .await
        .map_err(|error| format!("could not identify interrupted template builds: {error}"))?;
    let state = read_template_state(&update.paths.template_state)?;
    for InstanceConfig { name, config } in instances {
        let name = name.as_str();
        let candidate = name.starts_with(&candidate_prefix)
            && config
                .get("user.cloudroom.template.request")
                .is_some_and(|request| !request.is_empty());
        let canary = name.starts_with(CANARY_PREFIX)
            && config
                .get("user.cloudroom.canary")
                .is_some_and(|tag| tag == "true");
        let keep = state.as_ref().is_some_and(|state| {
            name == state.pointer.active().name.as_str()
                || state
                    .pointer
                    .previous()
                    .is_some_and(|generation| name == generation.name.as_str())
        });
        if (candidate || canary) && !keep {
            TemplateName::new(name).map_err(|error| error.to_string())?;
            driver.delete(name).await.map_err(|error| {
                format!("could not remove interrupted template instance {name}: {error}")
            })?;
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
    runtime: &'a Runtime,
    driver: &'a LxcSandboxDriver,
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
            .env("LXD_SOCKET", self.driver.socket_path())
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
            ("--acp-manifest", &update.conf.acp_agents_manifest),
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

        let env_file = update.stage.join("canary-core.env");
        self.launch(&env_file, port).map_err(|error| {
            self.record_failure(
                CandidateFailureStage::CanaryLaunch,
                error,
                meta.core_version.as_str(),
            )
        })?;

        let mut log_warning = |msg: &str| runner.log(format_args!("{msg}"));
        let output = verify_promote(
            &VerifyPromoteParams {
                state_path: &update.paths.template_state,
                request_id: update.spec.id.as_str(),
                name: &self.name,
                builder_sha: update.resolved_sha,
                core_version: meta.core_version.as_str(),
                core_sha256: meta.core_sha256.as_str(),
                requested_core_version: (!inputs.core_version.is_empty())
                    .then_some(inputs.core_version.as_str()),
                canary_name: &self.canary,
                lxc_socket: Some(self.driver.socket_path()),
                token_file: &env_file,
                callback_port: port,
                gpu: inputs.gpu,
            },
            &mut log_warning,
        )
        .map_err(|error| {
            runner.log(format_args!("{error}"));
            format!(
                "candidate {} failed verification or promotion; see status",
                self.name
            )
        })?;
        runner.log(format_args!("{output}"));
        runner.log(format_args!(
            "Template promotion complete: active={} (builder={}, core={})",
            self.name,
            update.short_sha(),
            meta.core_version
        ));
        Ok(())
    }

    fn launch(&self, env_file: &Path, port: u16) -> ApplyResult<()> {
        let runner = &self.update.runner;
        runner.log(format_args!(
            "Launching ephemeral canary '{}' from '{}'...",
            self.canary, self.name
        ));
        let token = random_hex_32().map_err(|_| "failed to generate canary token".to_owned())?;
        let short = &self.update.resolved_sha[..8];
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(env_file)
            .map_err(|error| format!("creating canary core.env: {error}"))?;
        let core_env = format!(
            "CLOUDROOM_TOKEN={token}\nCLOUDROOM_LISTEN=127.0.0.1:{DEFAULT_CORE_PORT}\nCLOUDROOM_STORE=canary_{short}\nCLOUDROOM_STATE_DIR=/var/lib/cloudroom/history\nCLOUDROOM_ACCOUNT_HOME=/home/cloudroom-agent\nCLOUDROOM_API_URL=http://127.0.0.1:{port}/api/core\nCLOUDROOM_LOCAL_HISTORY=1\n"
        )
        .into_bytes();
        file.write_all(&core_env)
            .map_err(|error| format!("writing canary core.env: {error}"))?;
        self.runtime
            .block_on(self.driver.create_canary(
                &self.canary,
                CreateCanaryOptions {
                    template: self.name.clone(),
                    profile: self.update.conf.sandbox_profile.clone(),
                    callback_port: port,
                    core_env,
                },
            ))
            .map_err(|error| format!("failed to launch canary: {error}"))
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
        if let Err(err) = record_failure(FailureParams {
            state_path: &update.paths.template_state,
            request_id: update.spec.id.as_str(),
            candidate_name: &self.name,
            builder_sha: update.resolved_sha,
            core_version: (!core_version.is_empty()).then_some(core_version),
            stage,
            reason: &reason,
        }) {
            update.runner.log(format_args!(
                "WARNING: failed to persist template failure state: {err}"
            ));
        }
        format!("template update failed at {}: {reason}", stage.as_str())
    }

    fn clean_up(&self) {
        let update = self.update;
        let delete = |name| {
            if let Err(error) = self.runtime.block_on(self.driver.delete(name)) {
                update
                    .runner
                    .log(format_args!("could not remove {name}: {error}"));
            }
        };
        delete(&self.canary);
        if let Ok(state) = read_template_state(&update.paths.template_state)
            && state.is_none_or(|state| state.active_template_name().as_str() != self.name)
        {
            delete(&self.name);
        }
    }
}
