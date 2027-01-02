use super::transaction::{Swap, TransactionKind, sibling};
use super::{ApplyResult, OPT_DIR, Update, template};
use cloudroom_selfhost_protocol::update::{GitSha, UpdateOperation};
use std::fs;
use std::path::{Path, PathBuf};

pub(super) fn run(update: &mut Update<'_>) -> ApplyResult<String> {
    let ansible = update
        .runner
        .find("ansible-playbook")
        .ok_or_else(|| "ansible-playbook not found (install ansible-core)".to_owned())?;
    let mut source = update.stage.join("selfhost");
    let release = update.stage.join("release");
    let from_release = update.conf.local_selfhost_repo.is_empty();
    if from_release {
        let release_input = if update.conf.local_release_dir.is_empty() {
            update.git_ref().to_owned()
        } else {
            Path::new(&update.conf.local_release_dir)
                .join(update.git_ref())
                .to_string_lossy()
                .into_owned()
        };
        update.runner.run(
            update
                .runner
                .command("bash")
                .arg("/usr/local/lib/cloudroom-selfhost/stage-release.sh")
                .arg(update.spec.repo.as_str())
                .arg(release_input)
                .arg(&release),
        )?;
        source = release.join("source");
        let revision = fs::read_to_string(release.join("SOURCE_REVISION"))
            .map_err(|error| format!("reading SOURCE_REVISION: {error}"))?;
        *update.resolved_sha = GitSha::new(revision)
            .map_err(|error| error.to_string())?
            .to_string();
    } else {
        update.clone_pinned_repo(&source)?;
    }

    let playbook = source.join("infra/server.yml");
    if !playbook.is_file() {
        return Err(format!(
            "missing infra/server.yml in {}@{}",
            update.spec.repo,
            update.short_sha()
        ));
    }
    let plan = matches!(update.spec.operation, UpdateOperation::InfraPlan { .. });
    let mut command = update.runner.command(ansible);
    command
        .env("ANSIBLE_CONFIG", source.join("infra/ansible.cfg"))
        .args(["-i", "localhost,", "-c", "local"])
        .arg(playbook)
        .args(["-e", &format!("cloudroom_repo_root={}", source.display())])
        .args([
            "-e",
            &format!("cloudroom_builder_sha={}", update.resolved_sha),
        ]);
    if from_release {
        command.args(["-e", &format!("cloudroom_artifacts={}", release.display())]);
    }
    if plan {
        update.runner.log(format_args!(
            "Running declarative drift plan (ansible-playbook --check --diff)..."
        ));
        command.arg("--check");
    } else {
        if from_release {
            start_infra_transaction(update)?;
        }
        update.runner.log(format_args!(
            "Converging durable server infrastructure (ansible-playbook)..."
        ));
    }
    update.runner.run(command.arg("--diff")).map_err(|_| {
        format!(
            "{} failed for {}@{}",
            update.spec.operation.kind().as_str(),
            update.spec.repo,
            update.short_sha()
        )
    })?;

    let revision = format!("{} @ {}", update.git_ref(), update.short_sha());
    if plan {
        Ok(format!(
            "Infra drift plan complete ({revision}); see status.log for diff"
        ))
    } else {
        if from_release {
            template::build_and_promote(update, &source)?;
        }
        Ok(format!("Converged server infrastructure ({revision})"))
    }
}

fn start_infra_transaction(update: &Update<'_>) -> ApplyResult<()> {
    let opt = Path::new(OPT_DIR);
    let targets = [
        opt.join("cloudroom-stdb-bridge"),
        opt.join("cloudroom-self-update-apply"),
        opt.join("cloudroom_stdb_module.wasm"),
        opt.join("spacetimedb"),
        PathBuf::from("/opt/cloudroom-gui"),
        opt.join("verified-release"),
    ];
    let mut swaps = Vec::with_capacity(targets.len());
    for live in targets {
        swaps.push(Swap::new(
            live.clone(),
            sibling(&live, ".infra-prev"),
            sibling(&live, ".infra-restore"),
            false,
        )?);
    }
    let restart_gui = Path::new("/opt/cloudroom-gui").symlink_metadata().is_ok();
    update.start_transaction(
        TransactionKind::Infra {
            database: update.conf.stdb_db.clone(),
            restart_gui,
        },
        swaps,
    )?;
    Ok(())
}
