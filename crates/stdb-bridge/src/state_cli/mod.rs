mod canary;

use crate::stdb_client::{now_ms, unix_ms_to_iso8601};
use cloudroom_lxc_driver::{LxcClient, LxcSandboxDriver};
use cloudroom_selfhost_protocol::update::{
    CandidateFailureRecord, CandidateFailureStage, GitRef, GitRepo, GitSha, NonEmptyText,
    RequestId, SemVer, TemplateName, TemplateRegistryState, UpdateOperation, UpdateOperationKind,
    UpdateSpec,
};
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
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

pub(crate) fn now_template_stamp() -> String {
    unix_ms_to_iso8601(now_ms())
        .split_once('.')
        .expect("ISO8601 timestamp includes milliseconds")
        .0
        .replace(['-', 'T', ':'], "")
}

fn now_iso8601() -> NonEmptyText {
    NonEmptyText::new(unix_ms_to_iso8601(now_ms())).expect("ISO8601 timestamp is non-empty")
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

fn req_flag<'a>(kv: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str, String> {
    kv.get(name)
        .map(String::as_str)
        .ok_or_else(|| format!("missing required option --{name}"))
}

pub fn run_state_cli(args: &[String]) -> Result<(), String> {
    let Some(subcmd) = args.first().map(String::as_str) else {
        return Err(
            "usage: cloudroom-stdb-bridge state <write-spec|verify-promote|record-failure|rollback|active-template|show-status> [options]"
                .to_owned(),
        );
    };
    let rest = &args[1..];
    let (kv, bools) = parse_flags(rest)?;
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

    let _template_lock = lock_template_directory(&state_path, true)?;
    let Some(current) = read_template_state(&state_path)? else {
        return Err(format!(
            "cannot record template failure: template state file {} does not exist",
            state_path.display()
        ));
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
            "previous": next.pointer.previous().map(|generation| generation.name.as_str()),
        })
    );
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
