use std::collections::HashMap;

use futures::stream::{self, StreamExt};

use crate::cli::CommonArgs;
use crate::models::JobSpec;
use crate::nix::{self, EvalResult};
use crate::op::{self, Operation};
use crate::ssh::HostKeyPolicy;
use crate::ui::Ui;

/// Filter, validate, build, and deploy the jobs for the given operation.
pub async fn run_deploy(
    operation: Operation,
    common: CommonArgs,
    evaluated: EvalResult,
    ui: &Ui,
) -> anyhow::Result<()> {
    let jobs = prepare_jobs(evaluated, &common, operation)?;
    let host_key_policy = host_key_policy(&common);
    let closures = build_closures(&jobs, &common, host_key_policy, ui).await?;
    deploy_closures(
        jobs,
        closures,
        common.parallel.max(1),
        operation,
        host_key_policy,
        !common.no_substitute_on_destination,
        ui,
    )
    .await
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

async fn build_closures(
    jobs: &HashMap<String, JobSpec>,
    common: &CommonArgs,
    host_key_policy: HostKeyPolicy,
    ui: &Ui,
) -> anyhow::Result<HashMap<String, String>> {
    ui.start_section("Building");
    let ordered_jobs: Vec<(String, &JobSpec)> = sorted_job_names(jobs)
        .into_iter()
        .map(|name| {
            let spec = &jobs[&name];
            (name, spec)
        })
        .collect();

    match nix::build_closures(&ordered_jobs, &common.build_host, host_key_policy, |name| {
        ui.finish_job_success(name);
    })
    .await
    {
        Ok(closures) => {
            ui.finish_section_success();
            Ok(closures)
        }
        Err(error) => {
            ui.finish_section_failure();
            Err(error)
        }
    }
}

async fn deploy_closures(
    jobs: HashMap<String, JobSpec>,
    closures: HashMap<String, String>,
    parallelism: usize,
    operation: Operation,
    host_key_policy: HostKeyPolicy,
    substitute_on_destination: bool,
    ui: &Ui,
) -> anyhow::Result<()> {
    ui.start_section("Deploying");
    let jobs = sorted_jobs(jobs);

    let results = stream::iter(jobs)
        .map(|(name, spec)| {
            let closure = closures[&name].clone();
            async move {
                let label = deployment_label(&name, &spec);
                let result = nix::deploy_closure(
                    &spec,
                    &closure,
                    operation,
                    host_key_policy,
                    substitute_on_destination,
                    |message| {
                        ui.report_job_progress(&label, message);
                    },
                )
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
