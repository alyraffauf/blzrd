use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::{self, StreamExt};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;

use crate::cli::CommonArgs;
use crate::models::JobSpec;
use crate::nix::{self, DeployOptions, EvalResult, PrewarmedTarget};
use crate::op::{self, Operation};
use crate::ssh::HostKeyPolicy;
use crate::ui::Ui;

struct PreCopyOutcome {
    prewarmed: Option<PrewarmedTarget>,
    copy_result: anyhow::Result<()>,
    copied_or_skipped: bool,
}

struct PreCopyTask {
    handle: JoinHandle<PreCopyOutcome>,
    progress_rx: mpsc::UnboundedReceiver<String>,
}

/// Filter, validate, build, and deploy the jobs for the given operation.
pub async fn run_deploy(
    operation: Operation,
    common: CommonArgs,
    evaluated: EvalResult,
    mut prewarmed_targets: HashMap<String, JoinHandle<anyhow::Result<PrewarmedTarget>>>,
    ui: &Ui,
) -> anyhow::Result<()> {
    let jobs = match prepare_jobs(evaluated, &common, operation) {
        Ok(jobs) => jobs,
        Err(error) => {
            abort_handles(prewarmed_targets);
            return Err(error);
        }
    };

    // Abort any pre-warmed connections for nodes filtered out after evaluation.
    prewarmed_targets.retain(|name, handle| {
        if jobs.contains_key(name) {
            true
        } else {
            handle.abort();
            false
        }
    });

    let options = DeployOptions {
        operation,
        host_key_policy: host_key_policy(&common),
        substitute_on_destination: !common.no_substitute_on_destination,
    };
    let parallelism = common.parallel.max(1);

    let (closures, precopy_tasks) =
        build_and_precopy(&jobs, &common, options, parallelism, prewarmed_targets, ui).await?;

    deploy_closures(jobs, closures, precopy_tasks, parallelism, options, ui).await
}

fn prepare_jobs(
    evaluated: EvalResult,
    common: &CommonArgs,
    operation: Operation,
) -> anyhow::Result<HashMap<String, JobSpec>> {
    let EvalResult {
        mut jobs,
        unknown_skips,
    } = evaluated;

    for name in unknown_skips {
        Ui::print_warning(format!("ignoring unknown node '{name}' in --skip"));
    }

    jobs.retain(|name, _| !common.skip.iter().any(|skip_name| skip_name == name));
    if !common.nodes.is_empty() {
        jobs.retain(|name, _| common.nodes.iter().any(|node_name| node_name == name));
    }

    op::validate(&jobs, operation)?;
    Ok(jobs)
}

fn host_key_policy(common: &CommonArgs) -> HostKeyPolicy {
    if common.accept_new_host_keys {
        HostKeyPolicy::AcceptNew
    } else {
        HostKeyPolicy::Strict
    }
}

async fn build_and_precopy(
    jobs: &HashMap<String, JobSpec>,
    common: &CommonArgs,
    options: DeployOptions,
    parallelism: usize,
    mut prewarmed_targets: HashMap<String, JoinHandle<anyhow::Result<PrewarmedTarget>>>,
    ui: &Ui,
) -> anyhow::Result<(HashMap<String, String>, HashMap<String, PreCopyTask>)> {
    ui.start_section("Building");
    let ordered_jobs: Vec<(String, &JobSpec)> = sorted_job_names(jobs)
        .into_iter()
        .map(|name| {
            let spec = &jobs[&name];
            (name, spec)
        })
        .collect();

    let copy_semaphore = Arc::new(Semaphore::new(parallelism));
    let mut precopy_tasks: HashMap<String, PreCopyTask> = HashMap::with_capacity(jobs.len());

    let build_result = nix::build_closures(
        &ordered_jobs,
        &common.build_host,
        options.host_key_policy,
        |name, output_path| {
            ui.finish_job_success(name);

            let Some(spec) = jobs.get(name) else {
                return;
            };
            let target = spec.target();
            let output_path = output_path.to_owned();
            let prewarm_handle = prewarmed_targets.remove(name);
            let semaphore = Arc::clone(&copy_semaphore);
            let (progress_tx, progress_rx) = mpsc::unbounded_channel();

            // Start copying the closure to `/nix/store` on the target immediately
            // while remaining nodes finish building. Activation still waits for all
            // builds to succeed.
            let handle = tokio::spawn(async move {
                let prewarmed = match prewarm_handle {
                    Some(handle) => handle.await.ok().and_then(Result::ok),
                    None => None,
                };

                let profile_already_set = prewarmed
                    .as_ref()
                    .and_then(|p| p.current_profile.as_deref())
                    .is_some_and(|current| current == output_path);

                if profile_already_set {
                    return PreCopyOutcome {
                        prewarmed,
                        copy_result: Ok(()),
                        copied_or_skipped: true,
                    };
                }

                let _permit = semaphore.acquire().await.ok();
                let copy_result = nix::copy_closure(
                    &output_path,
                    &target,
                    options.host_key_policy,
                    options.substitute_on_destination,
                    |line| {
                        let _ = progress_tx.send(line.to_owned());
                    },
                )
                .await;
                let copied_or_skipped = copy_result.is_ok();
                PreCopyOutcome {
                    prewarmed,
                    copy_result,
                    copied_or_skipped,
                }
            });

            precopy_tasks.insert(
                name.to_owned(),
                PreCopyTask {
                    handle,
                    progress_rx,
                },
            );
        },
    )
    .await;

    match build_result {
        Ok(closures) => {
            ui.finish_section_success();
            Ok((closures, precopy_tasks))
        }
        Err(error) => {
            for task in precopy_tasks.into_values() {
                task.handle.abort();
            }
            abort_handles(prewarmed_targets);
            ui.finish_section_failure();
            Err(error)
        }
    }
}

async fn deploy_closures(
    jobs: HashMap<String, JobSpec>,
    closures: HashMap<String, String>,
    mut precopy_tasks: HashMap<String, PreCopyTask>,
    parallelism: usize,
    options: DeployOptions,
    ui: &Ui,
) -> anyhow::Result<()> {
    ui.start_section("Deploying");
    let jobs = sorted_jobs(jobs);

    let results = stream::iter(jobs)
        .map(|(name, spec)| {
            let closure = closures[&name].clone();
            let precopy = precopy_tasks.remove(&name);
            async move {
                let label = deployment_label(&name, &spec);
                let result = async {
                    let (prewarmed, already_copied) = match precopy {
                        Some(PreCopyTask {
                            handle,
                            mut progress_rx,
                        }) => {
                            if !handle.is_finished() {
                                ui.report_job_progress(&label, "Copying closure");
                                while let Some(message) = progress_rx.recv().await {
                                    ui.report_job_progress(&label, &message);
                                }
                            }
                            let outcome = handle
                                .await
                                .map_err(|err| anyhow::anyhow!("copy task panicked: {err}"))?;
                            if let Err(error) = outcome.copy_result {
                                if let Some(prewarmed) = outcome.prewarmed {
                                    prewarmed.connection.close().await;
                                }
                                return Err(error);
                            }
                            (outcome.prewarmed, outcome.copied_or_skipped)
                        }
                        None => (None, false),
                    };

                    nix::deploy_closure(
                        &spec,
                        &closure,
                        options,
                        prewarmed,
                        already_copied,
                        |message| {
                            ui.report_job_progress(&label, message);
                        },
                    )
                    .await
                }
                .await;

                match &result {
                    Ok(()) => ui.finish_job_success(&label),
                    Err(error) => ui.finish_job_failure(&label, format_args!("{error:#}")),
                }
                result
            }
        })
        .buffer_unordered(parallelism)
        .collect::<Vec<_>>()
        .await;

    if results.iter().any(Result::is_err) {
        ui.finish_section_failure();
        anyhow::bail!("deployment failed");
    }

    ui.finish_section_success();
    Ok(())
}

fn abort_handles<T>(handles: HashMap<String, JoinHandle<T>>) {
    for handle in handles.into_values() {
        handle.abort();
    }
}

fn sorted_job_names(jobs: &HashMap<String, JobSpec>) -> Vec<String> {
    let mut names: Vec<_> = jobs.keys().cloned().collect();
    names.sort();
    names
}

fn sorted_jobs(jobs: HashMap<String, JobSpec>) -> Vec<(String, JobSpec)> {
    let mut jobs: Vec<_> = jobs.into_iter().collect();
    jobs.sort_by(|(left_name, _), (right_name, _)| left_name.cmp(right_name));
    jobs
}

fn deployment_label(name: &str, spec: &JobSpec) -> String {
    format!("{name} -> {}", spec.target())
}
