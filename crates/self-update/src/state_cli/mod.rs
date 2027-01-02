pub(crate) mod canary;

use cloudroom_host_state::{
    lock_template_directory, now_iso8601, read_regular_string_nofollow, read_template_state,
    write_json_atomic,
};
use cloudroom_lxc_driver::{LxcClient, LxcSandboxDriver};
use cloudroom_selfhost_protocol::update::{
    CandidateFailureRecord, CandidateFailureStage, GitRef, GitRepo, GitSha, NonEmptyText,
    RequestId, SemVer, TemplateName, TemplateRegistryState, UpdateOperation, UpdateOperationKind,
    UpdateSpec,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const RESULT_JSON_MAX_BYTES: usize = 1024 * 1024;

pub(crate) fn lxd_runtime(
    socket: Option<&str>,
) -> Result<(tokio::runtime::Runtime, LxcSandboxDriver), String> {
    let socket = LxcClient::resolve_socket(socket).map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not initialize LXD runtime: {error}"))?;
    Ok((runtime, LxcSandboxDriver::new(socket)))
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
        if key == "gpu" {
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

pub(super) fn req_flag<'a>(
    kv: &'a BTreeMap<String, String>,
    name: &str,
) -> Result<&'a str, String> {
    kv.get(name)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required option --{name}"))
}

pub fn run_state_cli(args: &[String]) -> Result<(), String> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(
            "usage: cloudroom-self-update-apply state <write-spec|verify-promote|record-failure|rollback|active-template|show-status> [options]"
                .to_owned(),
        );
    };
    let (kv, bools) = parse_flags(&args[1..])?;
    let has_flag = |f: &str| bools.iter().any(|b| b == f);

    match subcmd {
        "write-spec" => cmd_write_spec(&kv, has_flag("gpu")),
        "verify-promote" => canary::cmd_verify_promote(&kv, has_flag("gpu")),
        "record-failure" => cmd_record_failure(&kv),
        "rollback" => cmd_rollback(&kv),
        "active-template" => cmd_active_template(&kv),
        "show-status" => cmd_show_status(&kv),
        other => Err(format!("unknown state subcommand: {other}")),
    }
}

pub(crate) struct FailureParams<'a> {
    pub state_path: &'a Path,
    pub request_id: &'a str,
    pub candidate_name: &'a str,
    pub builder_sha: &'a str,
    pub core_version: Option<&'a str>,
    pub stage: CandidateFailureStage,
    pub reason: &'a str,
}

pub(crate) fn record_failure(params: FailureParams<'_>) -> Result<Value, String> {
    let request_id = RequestId::new(params.request_id).map_err(|e| e.to_string())?;
    let candidate_name = TemplateName::new(params.candidate_name).map_err(|e| e.to_string())?;
    let builder_sha = GitSha::new(params.builder_sha).map_err(|e| e.to_string())?;
    let core_version = params
        .core_version
        .filter(|s| !s.trim().is_empty())
        .map(|s| SemVer::new(s.to_owned()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let reason = NonEmptyText::new(params.reason).map_err(|e| e.to_string())?;
    let now = now_iso8601();

    let _template_lock = lock_template_directory(params.state_path, true)?;
    let Some(current) = read_template_state(params.state_path)? else {
        return Err(format!(
            "cannot record template failure: template state file {} does not exist",
            params.state_path.display()
        ));
    };

    let updated = current.record_failure(CandidateFailureRecord {
        request_id,
        candidate_name,
        builder_sha,
        core_version,
        stage: params.stage,
        reason,
        finished_at: now,
    });
    write_json_atomic(params.state_path, &updated, 0o644)?;
    Ok(json!({
        "active": updated.active_template_name().as_str(),
        "status": "failed_recorded",
    }))
}

pub(crate) fn rollback(state_path: &Path, request_id: &str) -> Result<Value, String> {
    let request_id = RequestId::new(request_id).map_err(|e| e.to_string())?;
    let _template_lock = lock_template_directory(state_path, true)?;
    let Some(current) = read_template_state(state_path)? else {
        return Err(format!(
            "cannot rollback: template state file {} does not exist",
            state_path.display()
        ));
    };
    let next = current
        .rollback(request_id, now_iso8601())
        .map_err(|e| e.to_string())?;
    write_json_atomic(state_path, &next, 0o644)?;
    Ok(json!({
        "active": next.active_template_name().as_str(),
        "previous": next.pointer.previous().map(|generation| generation.name.as_str()),
    }))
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

    let ensure_no_template_opts = || {
        if core_version.is_some() || gpu {
            Err("--core-version and --gpu are only valid with source=template".to_owned())
        } else {
            Ok(())
        }
    };

    let operation = match kind {
        UpdateOperationKind::Ci => {
            ensure_no_template_opts()?;
            UpdateOperation::Ci {
                git_ref: git_ref.ok_or("--ref is required for source=ci")?,
            }
        }
        UpdateOperationKind::Release => {
            ensure_no_template_opts()?;
            UpdateOperation::Release {
                git_ref: git_ref.ok_or("--ref is required for source=release")?,
            }
        }
        UpdateOperationKind::Gui => {
            ensure_no_template_opts()?;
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
            ensure_no_template_opts()?;
            UpdateOperation::InfraPlan {
                git_ref: git_ref.ok_or("--ref is required for source=infra_plan")?,
            }
        }
        UpdateOperationKind::InfraApply => {
            ensure_no_template_opts()?;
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

fn cmd_record_failure(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let stage = CandidateFailureStage::parse(req_flag(kv, "stage")?).map_err(|e| e.to_string())?;
    let output = record_failure(FailureParams {
        state_path: &state_path,
        request_id: req_flag(kv, "request-id")?,
        candidate_name: req_flag(kv, "candidate-name")?,
        builder_sha: req_flag(kv, "builder-sha")?,
        core_version: kv.get("core-version").map(String::as_str),
        stage,
        reason: req_flag(kv, "reason")?,
    })?;
    println!("{output}");
    Ok(())
}

fn cmd_rollback(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let output = rollback(&state_path, req_flag(kv, "request-id")?)?;
    println!("{output}");
    Ok(())
}

fn cmd_active_template(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let Some(state) = read_template_state(&state_path)? else {
        return Err(format!(
            "template state file {} does not exist",
            state_path.display()
        ));
    };
    println!("{}", state.active_template_name());
    Ok(())
}

fn cmd_show_status(kv: &BTreeMap<String, String>) -> Result<(), String> {
    let state_path = PathBuf::from(req_flag(kv, "state")?);
    let result_path = PathBuf::from(req_flag(kv, "result")?);
    let auto_state_path = kv
        .get("auto-state")
        .map(PathBuf::from)
        .unwrap_or_else(|| result_path.with_file_name("auto-update-state.json"));

    let template_state: Option<TemplateRegistryState> = read_template_state(&state_path)?;
    let last_result: Option<Value> =
        read_regular_string_nofollow(&result_path, RESULT_JSON_MAX_BYTES)?
            .map(|raw| {
                serde_json::from_str(&raw)
                    .map_err(|e| format!("invalid json in {}: {e}", result_path.display()))
            })
            .transpose()?;
    let auto_update_state =
        crate::self_update::auto_update::read_auto_update_state(&auto_state_path)?;

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "templateState": template_state,
            "lastResult": last_result,
            "autoUpdateState": auto_update_state,
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}
