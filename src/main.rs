use std::collections::HashMap;
use std::process::ExitCode;

mod cli;
mod models;
mod nix;
mod op;
mod process;
mod ssh;
mod ui;
mod workflow;

use ui::{ColumnWidths, JobRecord, RunBanner, SectionConfig, Ui};
use workflow::RunError;

#[tokio::main]
async fn main() -> ExitCode {
    let args = cli::parse_cli();

    let ui = Ui::new();
    // Logging level comes from `RUST_LOG` (default `info`). Set
    // `RUST_LOG=debug` to see every subprocess command and its output.
    ui.init_logger();
    ui.install_panic_hook();

    tokio::select! {
        code = run(args, &ui) => code,
        _ = tokio::signal::ctrl_c() => {
            ui.finalize_interrupted();
            ExitCode::from(130)
        }
    }
}

async fn run(args: cli::Cli, ui: &Ui) -> ExitCode {
    let (op, common) = args.command.into_deploy();
    let host_key_policy = if common.accept_new_host_keys {
        ssh::HostKeyPolicy::AcceptNew
    } else {
        ssh::HostKeyPolicy::Strict
    };

    ui.print_banner(RunBanner {
        operation: op,
        flake: &args.flake,
        build_host: &common.build_host,
        parallel: common.parallel,
    });

    ui.start_section(SectionConfig {
        name: "Evaluating".to_owned(),
        step_index: 1,
        step_total: 3,
        subtitle: None,
        total_jobs: None,
        active_label: format!("Evaluating {}", args.flake),
        columns: ColumnWidths::streaming_defaults(),
    });

    let mut prewarmed_targets = HashMap::new();
    let eval_result = nix::eval_deployments(
        &args.flake,
        &common.nodes,
        &common.skip,
        common.eval_workers,
        |name, spec| {
            ui.finish_job_success(&JobRecord {
                name: name.to_owned(),
                system: spec.system,
                target: Some(spec.target()),
                note: None,
                duration: None,
            });
            if host_key_policy == ssh::HostKeyPolicy::Strict
                && !(op == op::Operation::Boot && spec.system != models::SystemType::Nixos)
            {
                let spec_clone = spec.clone();
                prewarmed_targets.insert(
                    name.to_owned(),
                    tokio::spawn(
                        async move { nix::prewarm_target(&spec_clone, host_key_policy).await },
                    ),
                );
            }
        },
    )
    .await;

    let evaluated = match eval_result {
        Ok(result) => {
            ui.finish_section_success("evaluated");
            result
        }
        Err(error) => {
            for handle in prewarmed_targets.into_values() {
                handle.abort();
            }
            ui.finish_section_failure();
            ui.print_error(&error);
            ui.finalize_failure(0, 0, 0);
            return ExitCode::FAILURE;
        }
    };

    match workflow::run_deploy(op, common, evaluated, prewarmed_targets, ui).await {
        Ok(deployed) => {
            ui.finalize_success(deployed);
            ExitCode::SUCCESS
        }
        Err(RunError::AlreadyReported(stats)) => {
            ui.finalize_failure(stats.succeeded, stats.failed, stats.total);
            ExitCode::FAILURE
        }
        Err(RunError::Unreported(error)) => {
            ui.print_error(&error);
            ui.finalize_failure(0, 0, 0);
            ExitCode::FAILURE
        }
    }
}
