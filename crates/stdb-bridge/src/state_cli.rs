//! Typed CLI for self-update specs, results, and atomic template pointer state.
//!
//! Invoked via `cloudroom-stdb-bridge state <subcommand>` so host update scripts
//! share the exact closed state machines in `cloudroom-selfhost-protocol` with
//! zero duplicated parsers or implicit state transitions.

use crate::stdb_client::{now_ms, unix_ms_to_iso8601};
use cloudroom_selfhost_protocol::update::{
    CandidateFailureRecord, CandidateFailureStage, GitRef, GitRepo, GitSha, NonEmptyText,
    RequestId, SemVer, Sha256Hex, TemplateGeneration, TemplateName, TemplatePromotionPhase,
    TemplateRegistryState, UpdateOperation, UpdateOperationKind, UpdateResult, UpdateResultStatus,
    UpdateSpec,
};
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T, mode: u32) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let suffix = &Uuid::new_v4().simple().to_string()[..8];
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let tmp_path = path.with_file_name(format!(".{file_name}.tmp.{suffix}"));
    let mut encoded =
        serde_json::to_vec_pretty(value).map_err(|e| format!("json encode failed: {e}"))?;
    encoded.push(b'\n');

    let write = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp_path)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(&encoded)?;
        file.sync_all()?;
        fs::rename(&tmp_path, path)?;
        File::open(state_directory(path))?.sync_all()
    };
    write().map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("failed to atomically write {}: {err}", path.display())
    })
}

fn state_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

// Holding a shared lock while LXD clones prevents pruning an in-flight source.
pub fn lock_template_directory(path: &Path, exclusive: bool) -> Result<Option<File>, String> {
    let dir = state_directory(path);
    let lock = match File::open(dir) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !exclusive => return Ok(None),
        Err(err) => {
            return Err(format!(
                "cannot open template directory {}: {err}",
                dir.display()
            ));
        }
    };
    if exclusive {
        lock.lock()
    } else {
        lock.lock_shared()
    }
    .map_err(|e| format!("cannot lock template directory {}: {e}", dir.display()))?;
    Ok(Some(lock))
}

pub fn read_template_state(path: &Path) -> Result<Option<TemplateRegistryState>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to read {}: {err}", path.display())),
    };
    let parsed: TemplateRegistryState = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid template state in {}: {e}", path.display()))?;
    Ok(Some(parsed))
}

fn now_iso8601() -> NonEmptyText {
    NonEmptyText::new(unix_ms_to_iso8601(now_ms())).expect("ISO8601 timestamp is non-empty")
}

fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn parse_flags(args: &[String]) -> Result<(BTreeMap<String, String>, Vec<String>), String> {
    let mut kv = BTreeMap::new();
    let mut bools = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let Some(key) = arg.strip_prefix("--") else {
            return Err(format!("unexpected positional argument: {arg}"));
        };
        if matches!(key, "gpu" | "shell") {
            bools.push(key.to_owned());
            i += 1;
            continue;
        }
        let Some(val) = args.get(i + 1) else {
            return Err(format!("missing value for --{key}"));
        };
        kv.insert(key.to_owned(), val.clone());
        i += 2;
    }
    Ok((kv, bools))
}

fn req_flag<'a>(kv: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str, String> {
    kv.get(name)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required option --{name}"))
}

pub fn run_state_cli(args: &[String]) -> Result<(), String> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(
            "usage: cloudroom-stdb-bridge state <write-spec|validate-spec|seed-legacy|verify-promote|record-failure|rollback|active-template|write-result|show-status> [options]"
                .to_owned(),
        );
    };
    let rest = &args[1..];
    let (kv, bools) = parse_flags(rest)?;
    let has_flag = |f: &str| bools.iter().any(|b| b == f);

    match subcmd {
        "write-spec" => cmd_write_spec(&kv, has_flag("gpu")),
        "validate-spec" => cmd_validate_spec(&kv, has_flag("shell")),
        "seed-legacy" => cmd_seed_legacy(&kv),
        "verify-promote" => cmd_verify_promote(&kv, has_flag("gpu")),
        "record-failure" => cmd_record_failure(&kv),
        "rollback" => cmd_rollback(&kv),
        "active-template" => cmd_active_template(&kv),
        "write-result" => cmd_write_result(&kv),
        "show-status" => cmd_show_status(&kv),
        other => Err(format!("unknown state subcommand: {other}")),
    }
}

fn cmd_write_spec(kv: &BTreeMap<String, String>, gpu: bool) -> Result<(), String> {
    let file = PathBuf::from(req_flag(kv, "file")?);
    let id = RequestId::new(req_flag(kv, "id")?).map_err(|e| e.to_string())?;
    let repo = GitRepo::new(req_flag(kv, "repo")?).map_err(|e| e.to_string())?;
    let kind = UpdateOperationKind::parse(req_flag(kv, "source")?).map_err(|e| e.to_string())?;
    let git_ref = kv
        .get("ref")
        .filter(|s| !s.is_empty())
        .map(|s| GitRef::new(s.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let core_version = kv
        .get("core-version")
        .filter(|s| !s.is_empty())
        .map(|s| SemVer::new(s.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;

    let operation = match kind {
        UpdateOperationKind::Ci => {
            if core_version.is_some() || gpu {
                return Err(
                    "--core-version and --gpu are only valid with source=template".to_owned(),
                );
            }
            UpdateOperation::Ci {
                git_ref: git_ref.ok_or("--ref is required for source=ci")?,
            }
        }
        UpdateOperationKind::Release => {
            if core_version.is_some() || gpu {
                return Err(
                    "--core-version and --gpu are only valid with source=template".to_owned(),
                );
            }
            UpdateOperation::Release {
                git_ref: git_ref.ok_or("--ref is required for source=release")?,
            }
        }
        UpdateOperationKind::Gui => {
            if core_version.is_some() || gpu {
                return Err(
                    "--core-version and --gpu are only valid with source=template".to_owned(),
                );
            }
            UpdateOperation::Gui {
                git_ref: git_ref.ok_or("--ref is required for source=gui")?,
            }
        }
        UpdateOperationKind::Template => UpdateOperation::Template {
            git_ref: git_ref.ok_or("--ref is required for source=template")?,
            core_version,
            gpu,
        },
        UpdateOperationKind::TemplateRollback => {
            if git_ref.is_some() || core_version.is_some() || gpu {
                return Err(
                    "template_rollback accepts no --ref, --core-version, or --gpu".to_owned(),
                );
            }
            UpdateOperation::TemplateRollback
        }
        UpdateOperationKind::InfraPlan => {
            if core_version.is_some() || gpu {
                return Err(
                    "--core-version and --gpu are only valid with source=template".to_owned(),
                );
            }
            UpdateOperation::InfraPlan {
                git_ref: git_ref.ok_or("--ref is required for source=infra_plan")?,
            }
        }
        UpdateOperationKind::InfraApply => {
            if core_version.is_some() || gpu {
                return Err(
                    "--core-version and --gpu are only valid with source=template".to_owned(),
                );
            }
            UpdateOperation::InfraApply {
                git_ref: git_ref.ok_or("--ref is required for source=infra_apply")?,
            }
        }
    };

    let spec = UpdateSpec {
        id,
        repo,
        operation,
    };
    write_json_atomic(&file, &spec, 0o644)
}

fn cmd_validate_spec(kv: &BTreeMap<String, String>, as_shell: bool) -> Result<(), String> {
    let file = PathBuf::from(req_flag(kv, "file")?);
    let raw = fs::read_to_string(&file)
        .map_err(|e| format!("failed to read spec {}: {e}", file.display()))?;
    let spec: UpdateSpec =
        serde_json::from_str(&raw).map_err(|e| format!("invalid spec.json: {e}"))?;

    if let Some(allowed_raw) = kv.get("allowed-repos") {
        let mut allowed = Vec::new();
        for token in allowed_raw.split(|c: char| c.is_whitespace() || c == ',') {
            let t = token.trim();
            if !t.is_empty() {
                allowed.push(GitRepo::new(t).map_err(|e| e.to_string())?);
            }
        }
        spec.ensure_repo_allowed(&allowed)
            .map_err(|e| e.to_string())?;
    }

    if as_shell {
        let ref_str = spec.operation.git_ref().map(GitRef::as_str).unwrap_or("");
        let (core_ver, gpu) = match &spec.operation {
            UpdateOperation::Template {
                core_version, gpu, ..
            } => (
                core_version.as_ref().map(SemVer::as_str).unwrap_or(""),
                if *gpu { "1" } else { "0" },
            ),
            _ => ("", "0"),
        };
        println!("REQ_ID={}", shell_quote(spec.id.as_str()));
        println!("SOURCE={}", shell_quote(spec.operation.kind().as_str()));
        println!("REF={}", shell_quote(ref_str));
        println!("REPO={}", shell_quote(spec.repo.as_str()));
        println!("CORE_VERSION={}", shell_quote(core_ver));
        println!("TEMPLATE_GPU={}", shell_quote(gpu));
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(&spec).map_err(|e| e.to_string())?
        );
    }
    Ok(())
}

fn cmd_seed_legacy(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let name = TemplateName::new(req_flag(kv, "name")?).map_err(|e| e.to_string())?;
    if let Some(existing) = read_template_state(&state_path)? {
        println!(
            "{}",
            json!({
                "seeded": false,
                "active": existing.active_template_name().as_str(),
            })
        );
        return Ok(());
    }
    let seeded =
        TemplateRegistryState::seed_legacy(name, now_iso8601()).map_err(|e| e.to_string())?;
    write_json_atomic(&state_path, &seeded, 0o644)?;
    println!(
        "{}",
        json!({
            "seeded": true,
            "active": seeded.active_template_name().as_str(),
        })
    );
    Ok(())
}

fn load_or_seed_legacy(
    state_path: &Path,
    seed_legacy_name: Option<&str>,
    candidate_name: &TemplateName,
) -> Result<Option<TemplateRegistryState>, String> {
    if let Some(existing) = read_template_state(state_path)? {
        return Ok(Some(existing));
    }
    if let Some(raw_legacy) = seed_legacy_name.filter(|s| !s.trim().is_empty()) {
        let legacy_name = TemplateName::new(raw_legacy).map_err(|e| e.to_string())?;
        if legacy_name != *candidate_name {
            let seeded = TemplateRegistryState::seed_legacy(legacy_name, now_iso8601())
                .map_err(|e| e.to_string())?;
            return Ok(Some(seeded));
        }
    }
    Ok(None)
}

fn cmd_verify_promote(kv: &BTreeMap<String, String>, gpu: bool) -> Result<(), String> {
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
    let lxc = req_flag(kv, "lxc")?;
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

    let existing = load_or_seed_legacy(
        &state_path,
        kv.get("seed-legacy").map(String::as_str),
        &name,
    )?;

    let phase = TemplatePromotionPhase::Idle
        .begin_build(request_id, name, builder_sha, requested_core_version, gpu)
        .map_err(|e| e.to_string())?
        .begin_canary(generation, canary_name.clone())
        .map_err(|e| e.to_string())?;

    if let Err((stage, reason)) =
        verify_canary(lxc, canary_name.as_str(), token_file, callback_port)
    {
        if let Ok(journal) = Command::new(lxc)
            .args([
                "exec",
                canary_name.as_str(),
                "--",
                "journalctl",
                "-u",
                "cloudroom.service",
                "-n",
                "40",
                "--no-pager",
            ])
            .output()
        {
            eprintln!("{}", String::from_utf8_lossy(&journal.stdout));
        }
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
            && let Some(registry) = existing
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
    let deleted = Command::new(lxc)
        .args(["delete", "--force", canary_name.as_str()])
        .output()
        .map_err(|err| err.to_string())?;
    if !deleted.status.success() {
        return Err(format!(
            "could not delete canary {canary_name}: {}",
            String::from_utf8_lossy(&deleted.stderr)
        ));
    }

    let phase = phase.canary_passed().map_err(|e| e.to_string())?;
    let _template_lock = lock_template_directory(&state_path, true)?;
    let (_promoted_phase, next_state, evicted) = phase
        .promote(existing, now_iso8601())
        .map_err(|e| e.to_string())?;

    write_json_atomic(&state_path, &next_state, 0o644)?;
    if let Some(name) = &evicted {
        match Command::new(lxc)
            .args(["delete", "--force", name.as_str()])
            .output()
        {
            Ok(output) if output.status.success() => {}
            Ok(output) => eprintln!(
                "could not prune {name}: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
            Err(err) => eprintln!("could not prune {name}: {err}"),
        }
    }

    println!(
        "{}",
        json!({
            "active": next_state.active_template_name().as_str(),
            "previous": next_state.pointer.previous().map(|s| s.name().as_str()),
            "evictedTemplate": evicted.as_ref().map(TemplateName::as_str),
        })
    );
    Ok(())
}

fn verify_canary(
    lxc: &str,
    name: &str,
    token_file: &str,
    callback_port: u16,
) -> Result<(), (CandidateFailureStage, String)> {
    use CandidateFailureStage::{
        CanaryAgentSudo, CanaryCallback, CanaryCoreHealth, CanaryHarness, CanarySystemd,
    };

    let exec = |args: &[&str]| {
        Command::new(lxc)
            .args(["exec", name, "--"])
            .args(args)
            .output()
            .map_err(|e| e.to_string())
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let output = exec(&["systemctl", "is-active", "cloudroom.service"])
            .map_err(|e| (CanarySystemd, e))?;
        let status = String::from_utf8_lossy(&output.stdout);
        match status.trim() {
            "active" => break,
            "failed" => {
                return Err((
                    CanarySystemd,
                    "cloudroom.service failed in the canary".to_owned(),
                ));
            }
            _ if Instant::now() >= deadline => {
                return Err((
                    CanarySystemd,
                    "cloudroom.service did not become active in the canary".to_owned(),
                ));
            }
            _ => std::thread::sleep(Duration::from_secs(1)),
        }
    }

    let env = fs::read_to_string(token_file).map_err(|e| (CanaryCoreHealth, e.to_string()))?;
    let token = env
        .lines()
        .find_map(|line| line.strip_prefix("CLOUDROOM_TOKEN="))
        .ok_or_else(|| (CanaryCoreHealth, "canary token is missing".to_owned()))?;
    let auth = format!("Authorization: Bearer {token}");
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let output = exec(&[
            "curl",
            "-fsS",
            "--max-time",
            "3",
            "-H",
            &auth,
            "http://127.0.0.1:9840/v1/health",
        ])
        .map_err(|e| (CanaryCoreHealth, e))?;
        if output.status.success()
            && let Ok(body) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            && body.get("status").and_then(serde_json::Value::as_str) == Some("ready")
        {
            break;
        }
        if Instant::now() >= deadline {
            return Err((
                CanaryCoreHealth,
                "Core /v1/health did not report ready in the canary".to_owned(),
            ));
        }
        std::thread::sleep(Duration::from_secs(1));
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
    .map_err(|e| (CanaryHarness, e))?;
    let capabilities = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        .ok()
        .filter(|_| output.status.success());
    let harnesses = capabilities
        .as_ref()
        .and_then(|body| body["harnesses"].as_array())
        .ok_or_else(|| (CanaryHarness, "Core did not list its harnesses".to_owned()))?;
    let registered: BTreeMap<_, _> = harnesses
        .iter()
        .filter_map(|harness| Some((harness["id"].as_str()?, harness)))
        .collect();
    // This is the native harness set from the pinned upstream Core. GUI aliases reuse Pi.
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
    if !exec(&["curl", "-fsS", "--max-time", "5", &url])
        .map_err(|e| (CanaryCallback, e))?
        .status
        .success()
    {
        return Err((
            CanaryCallback,
            "control-plane callback did not respond in the canary".to_owned(),
        ));
    }
    if !exec(&[
        "runuser",
        "-u",
        "cloudroom-agent",
        "--",
        "sudo",
        "-n",
        "true",
    ])
    .map_err(|e| (CanaryAgentSudo, e))?
    .status
    .success()
    {
        return Err((
            CanaryAgentSudo,
            "cloudroom-agent passwordless sudo failed in the canary".to_owned(),
        ));
    }
    Ok(())
}

fn cmd_record_failure(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let request_id = RequestId::new(req_flag(kv, "request-id")?).map_err(|e| e.to_string())?;
    let candidate_name =
        TemplateName::new(req_flag(kv, "candidate-name")?).map_err(|e| e.to_string())?;
    let builder_sha = GitSha::new(req_flag(kv, "builder-sha")?).map_err(|e| e.to_string())?;
    let core_version = kv
        .get("core-version")
        .filter(|s| !s.trim().is_empty())
        .map(|s| SemVer::new(s.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let stage = CandidateFailureStage::parse(req_flag(kv, "stage")?).map_err(|e| e.to_string())?;
    let reason = NonEmptyText::new(req_flag(kv, "reason")?).map_err(|e| e.to_string())?;
    let now = now_iso8601();

    let existing = load_or_seed_legacy(
        &state_path,
        kv.get("seed-legacy").map(String::as_str),
        &candidate_name,
    )?;

    let Some(current) = existing else {
        // No active template existed yet; do not invent a fake active pointer.
        return Ok(());
    };

    let updated = current.record_failure(CandidateFailureRecord {
        request_id,
        candidate_name,
        builder_sha,
        core_version,
        stage,
        reason,
        finished_at: now,
    });
    write_json_atomic(&state_path, &updated, 0o644)?;
    println!(
        "{}",
        json!({
            "active": updated.active_template_name().as_str(),
            "status": "failed_recorded",
        })
    );
    Ok(())
}

fn cmd_rollback(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let request_id = RequestId::new(req_flag(kv, "request-id")?).map_err(|e| e.to_string())?;
    let _template_lock = lock_template_directory(&state_path, true)?;
    let Some(current) = read_template_state(&state_path)? else {
        return Err(format!(
            "cannot rollback: template state file {} does not exist",
            state_path.display()
        ));
    };
    let next = current
        .rollback(request_id, now_iso8601())
        .map_err(|e| e.to_string())?;
    write_json_atomic(&state_path, &next, 0o644)?;
    println!(
        "{}",
        json!({
            "active": next.active_template_name().as_str(),
            "previous": next.pointer.previous().map(|s| s.name().as_str()),
        })
    );
    Ok(())
}

fn cmd_active_template(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let fallback = kv
        .get("fallback")
        .map(String::as_str)
        .unwrap_or("cloudroom-sandbox");
    match read_template_state(&state_path)? {
        Some(state) => println!("{}", state.active_template_name()),
        None => println!("{fallback}"),
    }
    Ok(())
}

fn cmd_write_result(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let file = PathBuf::from(req_flag(kv, "file")?);
    let id = RequestId::new(req_flag(kv, "id")?).map_err(|e| e.to_string())?;
    let status = UpdateResultStatus::parse(req_flag(kv, "status")?).map_err(|e| e.to_string())?;
    let source = UpdateOperationKind::parse(req_flag(kv, "source")?).map_err(|e| e.to_string())?;
    let repo = GitRepo::new(req_flag(kv, "repo")?).map_err(|e| e.to_string())?;
    let git_ref = kv
        .get("ref")
        .filter(|s| !s.trim().is_empty())
        .map(|s| GitRef::new(s.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let sha = kv
        .get("sha")
        .filter(|s| !s.trim().is_empty())
        .map(|s| NonEmptyText::new(s.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let message = NonEmptyText::new(req_flag(kv, "message")?).map_err(|e| e.to_string())?;
    let result = UpdateResult {
        id,
        status,
        source,
        git_ref,
        repo,
        sha,
        message,
        finished_at: now_iso8601(),
    };
    write_json_atomic(&file, &result, 0o644)
}

fn cmd_show_status(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let result_path = PathBuf::from(req_flag(kv, "result")?);

    let template_state = read_template_state(&state_path)?;
    let last_result: Option<serde_json::Value> = if result_path.exists() {
        let raw = fs::read_to_string(&result_path)
            .map_err(|e| format!("failed to read {}: {e}", result_path.display()))?;
        Some(
            serde_json::from_str(&raw)
                .map_err(|e| format!("invalid json in {}: {e}", result_path.display()))?,
        )
    } else {
        None
    };

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "templateState": template_state,
            "lastResult": last_result,
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}
