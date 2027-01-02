use super::{lxd_runtime, req_flag};
use cloudroom_host_state::{
    lock_template_directory, now_iso8601, read_template_state, write_json_atomic,
};
use cloudroom_lxc_driver::{ExecOptions, LxcSandboxDriver};
use cloudroom_selfhost_protocol::constants::{CANARY_PREFIX, DEFAULT_CORE_PORT};
use cloudroom_selfhost_protocol::update::{
    CandidateFailureRecord, CandidateFailureStage, GitSha, NonEmptyText, RequestId, SemVer,
    Sha256Hex, TemplateGeneration, TemplateName, TemplatePromotionPhase,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout_at};

const EXPECTED_HARNESSES: [&str; 16] = [
    "codex",
    "pi",
    "claude-code",
    "cursor",
    "fx",
    "opencode",
    "hermes",
    "devin",
    "droid",
    "kimi",
    "antigravity",
    "openclaw",
    "agent-zero",
    "omp",
    "dsh",
    "a0lite",
];

const EXPECTED_SKILLS: [&str; 6] = [
    "room-cli",
    "cloud-preview",
    "user-computer",
    "cloud-mac",
    "cloud-secrets",
    "director-scan",
];

pub(crate) struct VerifyPromoteParams<'a> {
    pub state_path: &'a Path,
    pub request_id: &'a str,
    pub name: &'a str,
    pub builder_sha: &'a str,
    pub core_version: &'a str,
    pub core_sha256: &'a str,
    pub requested_core_version: Option<&'a str>,
    pub canary_name: &'a str,
    pub lxc_socket: Option<&'a str>,
    pub token_file: &'a Path,
    pub callback_port: u16,
    pub gpu: bool,
}

pub(super) fn cmd_verify_promote(kv: &BTreeMap<String, String>, gpu: bool) -> Result<(), String> {
    if kv.contains_key("lxc") {
        return Err("unsupported option --lxc; use --lxc-socket".to_owned());
    }
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let token_file = PathBuf::from(req_flag(kv, "token-file")?);
    let callback_port = req_flag(kv, "callback-port")?
        .parse::<u16>()
        .map_err(|e| format!("invalid callback port: {e}"))?;
    let params = VerifyPromoteParams {
        state_path: &state_path,
        request_id: req_flag(kv, "request-id")?,
        name: req_flag(kv, "name")?,
        builder_sha: req_flag(kv, "builder-sha")?,
        core_version: req_flag(kv, "core-version")?,
        core_sha256: req_flag(kv, "core-sha256")?,
        requested_core_version: kv.get("requested-core-version").map(String::as_str),
        canary_name: req_flag(kv, "canary-name")?,
        lxc_socket: kv.get("lxc-socket").map(String::as_str),
        token_file: &token_file,
        callback_port,
        gpu,
    };
    let mut log_err = |msg: &str| eprintln!("{msg}");
    let output = verify_promote(&params, &mut log_err)?;
    println!("{output}");
    Ok(())
}

pub(crate) fn verify_promote(
    params: &VerifyPromoteParams<'_>,
    log_warning: &mut dyn FnMut(&str),
) -> Result<Value, String> {
    let request_id = RequestId::new(params.request_id).map_err(|e| e.to_string())?;
    let name = TemplateName::new(params.name).map_err(|e| e.to_string())?;
    let builder_sha = GitSha::new(params.builder_sha).map_err(|e| e.to_string())?;
    let core_version = SemVer::new(params.core_version).map_err(|e| e.to_string())?;
    let core_sha256 = Sha256Hex::new(params.core_sha256).map_err(|e| e.to_string())?;
    let requested_core_version = params
        .requested_core_version
        .filter(|s| !s.trim().is_empty())
        .map(|s| SemVer::new(s.to_owned()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let canary_name = TemplateName::new(params.canary_name).map_err(|e| e.to_string())?;
    if !canary_name.as_str().starts_with(CANARY_PREFIX) {
        return Err(format!("expected a disposable {CANARY_PREFIX}* instance"));
    }

    let now = now_iso8601();
    let generation = TemplateGeneration {
        name: name.clone(),
        builder_sha: builder_sha.clone(),
        core_version,
        core_sha256,
        gpu: params.gpu,
        promoted_at: now,
    };
    let phase = TemplatePromotionPhase::Idle
        .begin_build(
            request_id,
            name,
            builder_sha,
            requested_core_version,
            params.gpu,
        )
        .map_err(|e| e.to_string())?
        .begin_canary(generation, canary_name.clone())
        .map_err(|e| e.to_string())?;

    let (runtime, driver) = lxd_runtime(params.lxc_socket)?;
    let canary = canary_name.as_str();
    if let Err((stage, reason)) = runtime.block_on(verify_canary(
        &driver,
        canary,
        params.token_file,
        params.callback_port,
    )) {
        let journal = [
            "journalctl",
            "-u",
            "cloudroom.service",
            "-n",
            "40",
            "--no-pager",
        ];
        if let Ok(output) = runtime.block_on(driver.exec(
            canary,
            journal.map(str::to_owned).to_vec(),
            ExecOptions::default(),
        )) {
            log_warning(output.stdout());
        }
        let _template_lock = lock_template_directory(params.state_path, true)?;
        if let TemplatePromotionPhase::Failed {
            request_id,
            candidate_name,
            builder_sha,
            core_version,
            stage,
            reason,
        } = phase
            .fail(
                stage,
                NonEmptyText::new(reason.clone()).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?
            && let Some(registry) = read_template_state(params.state_path)?
        {
            let failed = registry.record_failure(CandidateFailureRecord {
                request_id,
                candidate_name,
                builder_sha,
                core_version,
                stage,
                reason,
                finished_at: now_iso8601(),
            });
            write_json_atomic(params.state_path, &failed, 0o644)?;
        }
        return Err(reason);
    }

    let phase = phase.canary_passed().map_err(|e| e.to_string())?;
    let _template_lock = lock_template_directory(params.state_path, true)?;
    let (_promoted_phase, next_state, evicted) = phase
        .promote(read_template_state(params.state_path)?, now_iso8601())
        .map_err(|e| e.to_string())?;

    runtime
        .block_on(driver.delete(canary))
        .map_err(|error| format!("could not delete canary {canary_name}: {error}"))?;

    write_json_atomic(params.state_path, &next_state, 0o644)?;
    if let Some(evicted_name) = &evicted
        && let Err(error) = runtime.block_on(driver.delete(evicted_name.as_str()))
    {
        log_warning(&format!("could not prune {evicted_name}: {error}"));
    }

    Ok(json!({
        "active": next_state.active_template_name().as_str(),
        "previous": next_state.pointer.previous().map(|generation| generation.name.as_str()),
        "evictedTemplate": evicted.as_ref().map(TemplateName::as_str),
    }))
}

async fn canary_exec(
    driver: &LxcSandboxDriver,
    name: &str,
    args: &[&str],
) -> Result<cloudroom_lxc_driver::ExecOutcome, cloudroom_lxc_driver::LxcError> {
    driver
        .exec(
            name,
            args.iter().map(|arg| (*arg).to_owned()).collect(),
            ExecOptions::default(),
        )
        .await
}

async fn wait_for_systemd(
    driver: &LxcSandboxDriver,
    name: &str,
) -> Result<(), (CandidateFailureStage, String)> {
    let stage = CandidateFailureStage::CanarySystemd;
    let on_timeout = || (stage, "cloudroom.service did not become active in the canary".to_owned());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let output = timeout_at(
            deadline,
            canary_exec(driver, name, &["systemctl", "is-active", "cloudroom.service"]),
        )
        .await
        .map_err(|_| on_timeout())?
        .map_err(|error| (stage, error.to_string()))?;
        match output.stdout().trim() {
            "active" => return Ok(()),
            "failed" => return Err((stage, "cloudroom.service failed in the canary".to_owned())),
            _ if output.timed_out() || Instant::now() >= deadline => return Err(on_timeout()),
            _ => sleep_until(deadline.min(Instant::now() + Duration::from_secs(1))).await,
        }
    }
}

async fn wait_for_core_health(
    driver: &LxcSandboxDriver,
    name: &str,
    auth: &str,
) -> Result<(), (CandidateFailureStage, String)> {
    let stage = CandidateFailureStage::CanaryCoreHealth;
    let on_timeout = || {
        (
            stage,
            "Core /v1/health did not report ready in the canary".to_owned(),
        )
    };
    let health_url = format!("http://127.0.0.1:{DEFAULT_CORE_PORT}/v1/health");
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let output = timeout_at(
            deadline,
            canary_exec(
                driver,
                name,
                &["curl", "-fsS", "--max-time", "3", "-H", auth, &health_url],
            ),
        )
        .await
        .map_err(|_| on_timeout())?
        .map_err(|error| (stage, error.to_string()))?;
        if output.exit_code() == Some(0)
            && let Ok(body) = serde_json::from_str::<Value>(output.stdout())
            && body.get("status").and_then(Value::as_str) == Some("ready")
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(on_timeout());
        }
        sleep_until(deadline.min(Instant::now() + Duration::from_secs(1))).await;
    }
}

async fn verify_harnesses(
    driver: &LxcSandboxDriver,
    name: &str,
    auth: &str,
) -> Result<(), (CandidateFailureStage, String)> {
    let stage = CandidateFailureStage::CanaryHarness;
    let caps_url = format!("http://127.0.0.1:{DEFAULT_CORE_PORT}/v1/capabilities?harness=codex");
    let output = canary_exec(
        driver,
        name,
        &["curl", "-fsS", "--max-time", "20", "-H", auth, &caps_url],
    )
    .await
    .map_err(|error| (stage, error.to_string()))?;
    let capabilities = serde_json::from_str::<Value>(output.stdout())
        .ok()
        .filter(|_| output.exit_code() == Some(0));
    let harnesses = capabilities
        .as_ref()
        .and_then(|body| body["harnesses"].as_array())
        .ok_or_else(|| (stage, "Core did not list its harnesses".to_owned()))?;
    let registered: BTreeMap<_, _> = harnesses
        .iter()
        .filter_map(|harness| Some((harness["id"].as_str()?, harness)))
        .collect();
    let missing: Vec<_> = EXPECTED_HARNESSES
        .into_iter()
        .filter(|id| !registered.contains_key(id))
        .collect();
    if !missing.is_empty() {
        return Err((
            stage,
            format!(
                "Core did not register these harnesses: {}",
                missing.join(", ")
            ),
        ));
    }
    if registered["codex"]["models"]
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        return Err((
            stage,
            "Core could not get a model catalog from Codex in the canary".to_owned(),
        ));
    }
    Ok(())
}

async fn verify_callback_and_sudo(
    driver: &LxcSandboxDriver,
    name: &str,
    callback_port: u16,
) -> Result<(), (CandidateFailureStage, String)> {
    let url = format!("http://127.0.0.1:{callback_port}/health");
    if canary_exec(driver, name, &["curl", "-fsS", "--max-time", "5", &url])
        .await
        .map_err(|error| (CandidateFailureStage::CanaryCallback, error.to_string()))?
        .exit_code()
        != Some(0)
    {
        return Err((
            CandidateFailureStage::CanaryCallback,
            "control-plane callback did not respond in the canary".to_owned(),
        ));
    }
    if canary_exec(
        driver,
        name,
        &["runuser", "-u", "cloudroom-agent", "--", "sudo", "-n", "true"],
    )
    .await
    .map_err(|error| (CandidateFailureStage::CanaryAgentSudo, error.to_string()))?
    .exit_code()
        != Some(0)
    {
        return Err((
            CandidateFailureStage::CanaryAgentSudo,
            "cloudroom-agent passwordless sudo failed in the canary".to_owned(),
        ));
    }
    Ok(())
}

async fn verify_room_cli_and_skills(
    driver: &LxcSandboxDriver,
    name: &str,
) -> Result<(), (CandidateFailureStage, String)> {
    let stage = CandidateFailureStage::CanaryHarness;
    if canary_exec(
        driver,
        name,
        &[
            "sh",
            "-c",
            "test -x /usr/local/bin/room-cli && test -S /run/cloudroom/mac.sock && test -S /run/cloudroom/preview.sock",
        ],
    )
    .await
    .map_err(|error| (stage, error.to_string()))?
    .exit_code()
        != Some(0)
    {
        return Err((
            stage,
            "room-cli executable or mac.sock/preview.sock sockets are missing in the canary"
                .to_owned(),
        ));
    }
    for skill in EXPECTED_SKILLS {
        let skill_path = format!("/home/cloudroom-agent/.agents/skills/{skill}/SKILL.md");
        if canary_exec(driver, name, &["test", "-f", &skill_path])
            .await
            .map_err(|error| (stage, error.to_string()))?
            .exit_code()
            != Some(0)
        {
            return Err((
                stage,
                format!("Core built-in skill is missing in the canary: {skill_path}"),
            ));
        }
    }
    let providers = canary_exec(
        driver,
        name,
        &[
            "runuser",
            "-u",
            "cloudroom-agent",
            "--",
            "/usr/local/bin/room-cli",
            "provider",
            "list",
            "--json",
        ],
    )
    .await
    .map_err(|error| (stage, error.to_string()))?;
    let has_codex = serde_json::from_str::<Value>(providers.stdout())
        .ok()
        .filter(|_| providers.exit_code() == Some(0))
        .as_ref()
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.get("id").and_then(Value::as_str) == Some("codex"))
        });
    if !has_codex {
        return Err((
            stage,
            "room-cli provider list did not return codex in the canary".to_owned(),
        ));
    }
    Ok(())
}

async fn verify_canary(
    driver: &LxcSandboxDriver,
    name: &str,
    token_file: &Path,
    callback_port: u16,
) -> Result<(), (CandidateFailureStage, String)> {
    wait_for_systemd(driver, name).await?;
    let env = fs::read_to_string(token_file)
        .map_err(|e| (CandidateFailureStage::CanaryCoreHealth, e.to_string()))?;
    let token = env
        .lines()
        .find_map(|line| line.strip_prefix("CLOUDROOM_TOKEN="))
        .ok_or_else(|| {
            (
                CandidateFailureStage::CanaryCoreHealth,
                "canary token is missing".to_owned(),
            )
        })?;
    let auth = format!("Authorization: Bearer {token}");
    wait_for_core_health(driver, name, &auth).await?;
    verify_harnesses(driver, name, &auth).await?;
    verify_callback_and_sudo(driver, name, callback_port).await?;
    verify_room_cli_and_skills(driver, name).await
}
