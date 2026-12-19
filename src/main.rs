use std::collections::HashMap;

mod cli;
mod models;
mod nix;
mod op;
mod process;
mod ssh;
mod ui;
mod workflow;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = cli::parse_cli();

    // Logging level comes from `RUST_LOG` (default `info`). Set
    // `RUST_LOG=debug` to see every subprocess command and its output.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp(None)
        .format_target(false)
        .init();

    let ui = ui::Ui::new();
    let (op, common) = args.command.into_deploy();
    let host_key_policy = if common.accept_new_host_keys {
        ssh::HostKeyPolicy::AcceptNew
    } else {
        ssh::HostKeyPolicy::Strict
    };

    ui.start_section("Evaluating");
    let mut prewarmed_targets = HashMap::new();
    let eval_result = nix::eval_deployments(
        &args.flake,
        &common.nodes,
        &common.skip,
        common.eval_workers,
        |name, spec| {
            ui.finish_job_success(name);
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
            ui.finish_section_success();
            result
        }
        Err(error) => {
            for handle in prewarmed_targets.into_values() {
                handle.abort();
            }
            ui.finish_section_failure();
            ui.finalize_failure();
            return Err(error);
        }
    };

    match workflow::run_deploy(op, common, evaluated, prewarmed_targets, &ui).await {
        Ok(()) => ui.finalize_success(),
        Err(error) => {
            ui.finalize_failure();
            return Err(error);
        }
    }

    Ok(())
}
