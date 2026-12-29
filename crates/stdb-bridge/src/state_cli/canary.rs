use super::{
    lock_template_directory, lxd_runtime, now_iso8601, read_template_state, req_flag,
    write_json_atomic,
};
use cloudroom_lxc_driver::{ExecOptions, LxcSandboxDriver};
use cloudroom_selfhost_protocol::update::{
    CandidateFailureRecord, CandidateFailureStage, GitSha, NonEmptyText, RequestId, SemVer,
    Sha256Hex, TemplateGeneration, TemplateName, TemplatePromotionPhase,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::{Instant, sleep_until, timeout_at};

pub(super) fn cmd_verify_promote(kv: &BTreeMap<String, String>, gpu: bool) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let request_id = RequestId::new(req_flag(kv, "request-id")?).map_err(|e| e.to_string())?;
    let name = TemplateName::new(req_flag(kv, "name")?).map_err(|e| e.to_string())?;
    let builder_sha = GitSha::new(req_flag(kv, "builder-sha")?).map_err(|e| e.to_string())?;
    let core_version = SemVer::new(req_flag(kv, "core-version")?).map_err(|e| e.to_string())?;
    let core_sha256 = Sha256Hex::new(req_flag(kv, "core-sha256")?).map_err(|e| e.to_string())?;
    let requested_core_version = kv
        .get("requested-core-version")
        .filter(|s| !s.trim().is_empty())
        .map(|s| SemVer::new(s.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let canary_name = TemplateName::new(req_flag(kv, "canary-name")?).map_err(|e| e.to_string())?;
    if !canary_name.as_str().starts_with("room-canary-") {
        return Err("expected a disposable room-canary-* instance".to_owned());
    }
    if kv.contains_key("lxc") {
        return Err("unsupported option --lxc; use --lxc-socket".to_owned());
    }
    let token_file = req_flag(kv, "token-file")?;
    let callback_port = req_flag(kv, "callback-port")?
        .parse::<u16>()
        .map_err(|e| format!("invalid callback port: {e}"))?;

    let now = now_iso8601();
    let generation = TemplateGeneration {
        name: name.clone(),
        builder_sha: builder_sha.clone(),
        core_version,
        core_sha256,
        gpu,
        promoted_at: now.clone(),
    };

    let phase = TemplatePromotionPhase::Idle
        .begin_build(request_id, name, builder_sha, requested_core_version, gpu)
        .map_err(|e| e.to_string())?
        .begin_canary(generation, canary_name.clone())
        .map_err(|e| e.to_string())?;

    let (runtime, driver) = lxd_runtime(kv.get("lxc-socket").map(String::as_str))?;
    let canary = canary_name.as_str();
    if let Err((stage, reason)) =
        runtime.block_on(verify_canary(&driver, canary, token_file, callback_port))
    {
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
            eprintln!("{}", output.stdout());
        }
        let _template_lock = lock_template_directory(&state_path, true)?;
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
            && let Some(registry) = read_template_state(&state_path)?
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
            write_json_atomic(&state_path, &failed, 0o644)?;
        }
        return Err(reason);
    }

    let phase = phase.canary_passed().map_err(|e| e.to_string())?;
    let _template_lock = lock_template_directory(&state_path, true)?;
    let (_promoted_phase, next_state, evicted) = phase
        .promote(read_template_state(&state_path)?, now_iso8601())
        .map_err(|e| e.to_string())?;

    runtime
        .block_on(driver.delete(canary))
        .map_err(|error| format!("could not delete canary {canary_name}: {error}"))?;

    write_json_atomic(&state_path, &next_state, 0o644)?;
    if let Some(name) = &evicted
        && let Err(error) = runtime.block_on(driver.delete(name.as_str()))
    {
        eprintln!("could not prune {name}: {error}");
    }

    println!(
        "{}",
        json!({
            "active": next_state.active_template_name().as_str(),
            "previous": next_state.pointer.previous().map(|generation| generation.name.as_str()),
            "evictedTemplate": evicted.as_ref().map(TemplateName::as_str),
        })
    );
    Ok(())
}

async fn verify_canary(
    driver: &LxcSandboxDriver,
    name: &str,
    token_file: &str,
    callback_port: u16,
) -> Result<(), (CandidateFailureStage, String)> {
    use CandidateFailureStage::{
        CanaryAgentSudo, CanaryCallback, CanaryCoreHealth, CanaryHarness, CanarySystemd,
    };

    let exec = |args: &[&str]| {
        driver.exec(
            name,
            args.iter().map(|arg| (*arg).to_owned()).collect(),
            ExecOptions::default(),
        )
    };
    let systemd_timeout = || {
        (
            CanarySystemd,
            "cloudroom.service did not become active in the canary".to_owned(),
        )
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let output = timeout_at(
            deadline,
            exec(&["systemctl", "is-active", "cloudroom.service"]),
        )
        .await
        .map_err(|_| systemd_timeout())?
        .map_err(|error| (CanarySystemd, error.to_string()))?;
        match output.stdout().trim() {
            "active" => break,
            "failed" => {
                return Err((
                    CanarySystemd,
                    "cloudroom.service failed in the canary".to_owned(),
                ));
            }
            _ if output.timed_out() || Instant::now() >= deadline => return Err(systemd_timeout()),
            _ => sleep_until(deadline.min(Instant::now() + Duration::from_secs(1))).await,
        }
    }

    let env = fs::read_to_string(token_file).map_err(|e| (CanaryCoreHealth, e.to_string()))?;
    let token = env
        .lines()
        .find_map(|line| line.strip_prefix("CLOUDROOM_TOKEN="))
        .ok_or_else(|| (CanaryCoreHealth, "canary token is missing".to_owned()))?;
    let auth = format!("Authorization: Bearer {token}");
    let core_health_timeout = || {
        (
            CanaryCoreHealth,
            "Core /v1/health did not report ready in the canary".to_owned(),
        )
    };
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let output = timeout_at(
            deadline,
            exec(&[
                "curl",
                "-fsS",
                "--max-time",
                "3",
                "-H",
                &auth,
                "http://127.0.0.1:9840/v1/health",
            ]),
        )
        .await
        .map_err(|_| core_health_timeout())?
        .map_err(|error| (CanaryCoreHealth, error.to_string()))?;
        if output.exit_code() == Some(0)
            && let Ok(body) = serde_json::from_str::<serde_json::Value>(output.stdout())
            && body.get("status").and_then(serde_json::Value::as_str) == Some("ready")
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err(core_health_timeout());
        }
        sleep_until(deadline.min(Instant::now() + Duration::from_secs(1))).await;
    }

    let output = exec(&[
        "curl",
        "-fsS",
        "--max-time",
        "20",
        "-H",
        &auth,
        "http://127.0.0.1:9840/v1/capabilities?harness=codex",
    ])
    .await
    .map_err(|error| (CanaryHarness, error.to_string()))?;
    let capabilities = serde_json::from_str::<serde_json::Value>(output.stdout())
        .ok()
        .filter(|_| output.exit_code() == Some(0));
    let harnesses = capabilities
        .as_ref()
        .and_then(|body| body["harnesses"].as_array())
        .ok_or_else(|| (CanaryHarness, "Core did not list its harnesses".to_owned()))?;
    let registered: BTreeMap<_, _> = harnesses
        .iter()
        .filter_map(|harness| Some((harness["id"].as_str()?, harness)))
        .collect();
    let missing: Vec<_> = [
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
    ]
    .into_iter()
    .filter(|id| !registered.contains_key(id))
    .collect();
    if !missing.is_empty() {
        return Err((
            CanaryHarness,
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
            CanaryHarness,
            "Core could not get a model catalog from Codex in the canary".to_owned(),
        ));
    }

    let url = format!("http://127.0.0.1:{callback_port}/health");
    if exec(&["curl", "-fsS", "--max-time", "5", &url])
        .await
        .map_err(|error| (CanaryCallback, error.to_string()))?
        .exit_code()
        != Some(0)
    {
        return Err((
            CanaryCallback,
            "control-plane callback did not respond in the canary".to_owned(),
        ));
    }
    if exec(&[
        "runuser",
        "-u",
        "cloudroom-agent",
        "--",
        "sudo",
        "-n",
        "true",
    ])
    .await
    .map_err(|error| (CanaryAgentSudo, error.to_string()))?
    .exit_code()
        != Some(0)
    {
        return Err((
            CanaryAgentSudo,
            "cloudroom-agent passwordless sudo failed in the canary".to_owned(),
        ));
    }
    if exec(&[
        "sh",
        "-c",
        "test -x /usr/local/bin/room-cli && test -S /run/cloudroom/mac.sock && test -S /run/cloudroom/preview.sock",
    ])
    .await
    .map_err(|error| (CanaryHarness, error.to_string()))?
    .exit_code()
        != Some(0)
    {
        return Err((
            CanaryHarness,
            "room-cli executable or mac.sock/preview.sock sockets are missing in the canary"
                .to_owned(),
        ));
    }
    for skill in [
        "room-cli",
        "cloud-preview",
        "user-computer",
        "cloud-mac",
        "cloud-secrets",
        "director-scan",
    ] {
        let skill_path = format!("/home/cloudroom-agent/.agents/skills/{skill}/SKILL.md");
        if exec(&["test", "-f", &skill_path])
            .await
            .map_err(|error| (CanaryHarness, error.to_string()))?
            .exit_code()
            != Some(0)
        {
            return Err((
                CanaryHarness,
                format!("Core built-in skill is missing in the canary: {skill_path}"),
            ));
        }
    }
    let providers = exec(&[
        "runuser",
        "-u",
        "cloudroom-agent",
        "--",
        "/usr/local/bin/room-cli",
        "provider",
        "list",
        "--json",
    ])
    .await
    .map_err(|error| (CanaryHarness, error.to_string()))?;
    let provider_list = serde_json::from_str::<serde_json::Value>(providers.stdout())
        .ok()
        .filter(|_| providers.exit_code() == Some(0));
    let has_codex = provider_list
        .as_ref()
        .and_then(serde_json::Value::as_array)
        .is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| entry.get("id").and_then(serde_json::Value::as_str) == Some("codex"))
        });
    if !has_codex {
        return Err((
            CanaryHarness,
            "room-cli provider list did not return codex in the canary".to_owned(),
        ));
    }
    Ok(())
}
