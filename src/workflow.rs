use std::collections::HashMap;
use std::sync::Arc;

use futures::stream::{self, StreamExt};
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinHandle;

use crate::cli::CommonArgs;
use crate::models::JobSpec;
use crate::nix::{self, BuildLifecycle, DeployEvent, DeployOptions, EvalResult, PrewarmedTarget};
use crate::op::{self, Operation};
use crate::ssh::HostKeyPolicy;
use crate::ui::progress::{CopyTracker, CopyUpdate, LiveProgress};
use crate::ui::{ColumnWidths, JobRecord, SectionConfig, Ui};

#[derive(Debug, Clone, Copy, Default)]
pub struct DeployStats {
    pub succeeded: usize,
    pub failed: usize,
    pub total: usize,
}

pub enum RunError {
    /// Failure details were already printed on the individual job line(s).
    AlreadyReported(DeployStats),
    /// Top-level error not yet displayed in the UI.
    Unreported(anyhow::Error),
}

/// Aborts the wrapped task when dropped so nested background tasks cannot detach on cancellation.
struct AbortOnDrop<T>(Option<JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    fn new(handle: JoinHandle<T>) -> Self {
        Self(Some(handle))
    }

    async fn join(mut self) -> Result<T, tokio::task::JoinError> {
        self.0.take().expect("join consumes the only handle").await
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct PreCopyOutcome {
    prewarmed: Option<PrewarmedTarget>,
    copy_result: anyhow::Result<()>,
    copied_paths: u64,
    profile_already_set: bool,
}

struct PreCopyTask {
    handle: JoinHandle<PreCopyOutcome>,
    progress_rx: watch::Receiver<Option<CopyUpdate>>,
}

struct DeployPhaseConfig {
    parallelism: usize,
    options: DeployOptions,
    columns: ColumnWidths,
}

struct PreCopyScheduler<'a> {
    jobs: &'a HashMap<String, JobSpec>,
    prewarmed_targets: HashMap<String, JoinHandle<anyhow::Result<PrewarmedTarget>>>,
    copy_semaphore: Arc<Semaphore>,
    options: DeployOptions,
    precopy_tasks: HashMap<String, PreCopyTask>,
    ui: &'a Ui,
}

impl PreCopyScheduler<'_> {
    fn on_closure_ready(&mut self, name: &str, output_path: &str, note: Option<&str>) {
        let Some(spec) = self.jobs.get(name) else {
            return;
        };

        self.ui.finish_job_success(&JobRecord {
            name: name.to_owned(),
            system: spec.system,
            target: None,
            note: note.map(str::to_owned),
            duration: None,
        });

        let target = spec.target();
        let output_path = output_path.to_owned();
        let prewarm_handle = self.prewarmed_targets.remove(name).map(AbortOnDrop::new);
        let semaphore = Arc::clone(&self.copy_semaphore);
        let options = self.options;
        let (progress_tx, progress_rx) = watch::channel(None);

        // Start copying the closure to `/nix/store` on the target immediately
        // while remaining nodes finish building. Activation still waits for all
        // builds to succeed.
        let handle = tokio::spawn(async move {
            let prewarmed = match prewarm_handle {
                Some(handle) => handle.join().await.ok().and_then(Result::ok),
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
                    copied_paths: 0,
                    profile_already_set: true,
                };
            }

            let _permit = semaphore.acquire().await.ok();
            let mut tracker = CopyTracker::default();
            let copy_result = nix::copy_closure(
                &output_path,
                &target,
                options.host_key_policy,
                options.substitute_on_destination,
                |line| {
                    let update = tracker.ingest(line);
                    let _ = progress_tx.send(Some(update));
                },
            )
            .await;
            PreCopyOutcome {
                prewarmed,
                copy_result,
                copied_paths: tracker.copied_paths(),
                profile_already_set: false,
            }
        });

        self.precopy_tasks.insert(
            name.to_owned(),
            PreCopyTask {
                handle,
                progress_rx,
            },
        );
    }

    fn abort_all(self) {
        for task in self.precopy_tasks.into_values() {
            task.handle.abort();
        }
        abort_handles(self.prewarmed_targets);
    }
}

/// Filter, validate, build, and deploy the jobs for the given operation.
pub async fn run_deploy(
    operation: Operation,
    common: CommonArgs,
    evaluated: EvalResult,
    mut prewarmed_targets: HashMap<String, JoinHandle<anyhow::Result<PrewarmedTarget>>>,
    ui: &Ui,
) -> Result<usize, RunError> {
    let EvalResult {
        jobs,
        unknown_skips,
        // Keep evaluated `.drv` GC roots alive until deploy returns.
        gc_roots: _gc_roots,
    } = evaluated;

    report_unknown_skips(&unknown_skips, ui);
    let jobs = match prepare_jobs(jobs, &common, operation) {
        Ok(jobs) => jobs,
        Err(error) => {
            abort_handles(prewarmed_targets);
            return Err(RunError::Unreported(error));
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

    if jobs.is_empty() {
        return Ok(0);
    }

    let columns = ColumnWidths::from_jobs(&jobs);
    let options = DeployOptions {
        operation,
        host_key_policy: host_key_policy(&common),
        substitute_on_destination: !common.no_substitute_on_destination,
    };
    let parallelism = common.parallel.max(1);

    let (closures, precopy_tasks) = build_and_precopy(
        &jobs,
        &common,
        options,
        parallelism,
        columns,
        prewarmed_targets,
        ui,
    )
    .await?;

    let total = jobs.len();
    deploy_closures(
        jobs,
        closures,
        precopy_tasks,
        DeployPhaseConfig {
            parallelism,
            options,
            columns,
        },
        ui,
    )
    .await?;

    Ok(total)
}

fn report_unknown_skips(unknown_skips: &[String], ui: &Ui) {
    if unknown_skips.is_empty() {
        return;
    }

    for name in unknown_skips {
        ui.print_warning(format!("ignoring unknown node '{name}' in --skip"));
    }
    ui.print_blank_line();
}

fn prepare_jobs(
    mut jobs: HashMap<String, JobSpec>,
    common: &CommonArgs,
    operation: Operation,
) -> anyhow::Result<HashMap<String, JobSpec>> {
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
    columns: ColumnWidths,
    prewarmed_targets: HashMap<String, JoinHandle<anyhow::Result<PrewarmedTarget>>>,
    ui: &Ui,
) -> Result<(HashMap<String, String>, HashMap<String, PreCopyTask>), RunError> {
    let node_count = jobs.len();
    let subtitle = if common.build_host == "localhost" {
        Some(node_label(node_count))
    } else {
        Some(format!(
            "{} via {}",
            node_label(node_count),
            common.build_host
        ))
    };

    ui.start_section(SectionConfig {
        name: "Building".to_owned(),
        step_index: 2,
        step_total: 3,
        subtitle,
        total_jobs: Some(node_count),
        active_label: if common.build_host == "localhost" {
            "Building closures".to_owned()
        } else {
            format!("Building on {}", common.build_host)
        },
        columns,
    });

    let ordered_jobs: Vec<(String, &JobSpec)> = sorted_job_names(jobs)
        .into_iter()
        .map(|name| {
            let spec = &jobs[&name];
            (name, spec)
        })
        .collect();

    let mut scheduler = PreCopyScheduler {
        jobs,
        prewarmed_targets,
        copy_semaphore: Arc::new(Semaphore::new(parallelism)),
        options,
        precopy_tasks: HashMap::with_capacity(jobs.len()),
        ui,
    };

    let build_result = nix::build_closures(
        &ordered_jobs,
        &common.build_host,
        options.host_key_policy,
        |event| match event {
            BuildLifecycle::Started { name, stage } => {
                scheduler
                    .ui
                    .start_job(name, None, LiveProgress::Stage(stage.to_owned()));
            }
            BuildLifecycle::Activity(activity) => {
                scheduler.ui.set_phase_activity(activity);
            }
            BuildLifecycle::Cached { name, out_path } => {
                scheduler.on_closure_ready(name, out_path, Some("cached"));
            }
            BuildLifecycle::Built { name, out_path } => {
                scheduler.on_closure_ready(name, out_path, None);
            }
        },
    )
    .await;

    match build_result {
        Ok(closures) => {
            ui.finish_section_success("built");
            Ok((closures, scheduler.precopy_tasks))
        }
        Err(error) => {
            scheduler.abort_all();
            ui.finish_section_failure();
            Err(RunError::Unreported(error))
        }
    }
}

async fn deploy_closures(
    jobs: HashMap<String, JobSpec>,
    closures: HashMap<String, String>,
    mut precopy_tasks: HashMap<String, PreCopyTask>,
    phase: DeployPhaseConfig,
    ui: &Ui,
) -> Result<(), RunError> {
    let node_count = jobs.len();
    let subtitle = if node_count > 1 && phase.parallelism > 1 {
        let concurrency = phase.parallelism.min(node_count);
        Some(format!(
            "{} · {} · up to {concurrency} parallel",
            phase.options.operation,
            node_label(node_count)
        ))
    } else {
        Some(format!(
            "{} · {}",
            phase.options.operation,
            node_label(node_count)
        ))
    };

    ui.start_section(SectionConfig {
        name: "Deploying".to_owned(),
        step_index: 3,
        step_total: 3,
        subtitle,
        total_jobs: Some(node_count),
        active_label: "Deploying closures".to_owned(),
        columns: phase.columns,
    });

    let jobs = sorted_jobs(jobs);
    let results = stream::iter(jobs)
        .map(|(name, spec)| {
            let closure = closures[&name].clone();
            let precopy = precopy_tasks.remove(&name);
            deploy_single_node(name, spec, closure, precopy, phase.options, ui)
        })
        .buffer_unordered(phase.parallelism)
        .collect::<Vec<_>>()
        .await;

    let failed = results.iter().filter(|result| result.is_err()).count();
    let succeeded = results.len() - failed;
    if failed > 0 {
        ui.finish_section_failure();
        return Err(RunError::AlreadyReported(DeployStats {
            succeeded,
            failed,
            total: node_count,
        }));
    }

    ui.finish_section_success("deployed");
    Ok(())
}

async fn deploy_single_node(
    name: String,
    spec: JobSpec,
    closure: String,
    precopy: Option<PreCopyTask>,
    options: DeployOptions,
    ui: &Ui,
) -> anyhow::Result<()> {
    let target = spec.target();
    ui.start_job(
        &name,
        Some(target.clone()),
        LiveProgress::Stage("copying closure".to_owned()),
    );

    let mut copy_tracker = CopyTracker::default();
    let mut precopy_paths = 0u64;
    let mut profile_already_set = false;

    let result = async {
        let (prewarmed, already_copied) = match precopy {
            Some(PreCopyTask {
                handle,
                mut progress_rx,
            }) => {
                if !handle.is_finished() {
                    if let Some(latest) = progress_rx.borrow_and_update().clone() {
                        ui.update_job(&name, latest.live, latest.milestone.as_deref());
                    }
                    while progress_rx.changed().await.is_ok() {
                        if let Some(latest) = progress_rx.borrow().clone() {
                            ui.update_job(&name, latest.live, latest.milestone.as_deref());
                        }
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
                precopy_paths = outcome.copied_paths;
                profile_already_set = outcome.profile_already_set;
                (outcome.prewarmed, true)
            }
            None => (None, false),
        };

        nix::deploy_closure(
            &spec,
            &closure,
            options,
            prewarmed,
            already_copied,
            |event| {
                report_deploy_event(ui, &name, options.operation, &mut copy_tracker, event);
            },
        )
        .await
    }
    .await;

    let total_copied = precopy_paths.max(copy_tracker.copied_paths());
    let note = if profile_already_set {
        Some("up to date".to_owned())
    } else {
        match total_copied {
            0 => None,
            1 => Some("1 path".to_owned()),
            count => Some(format!("{count} paths")),
        }
    };

    match &result {
        Ok(()) => ui.finish_job_success(&JobRecord {
            name,
            system: spec.system,
            target: Some(target),
            note,
            duration: None,
        }),
        Err(error) => ui.finish_job_failure(
            &JobRecord {
                name,
                system: spec.system,
                target: Some(target),
                note: None,
                duration: None,
            },
            format_args!("{error:#}"),
        ),
    }

    result
}

fn report_deploy_event(
    ui: &Ui,
    name: &str,
    operation: Operation,
    copy_tracker: &mut CopyTracker,
    event: DeployEvent<'_>,
) {
    match event {
        DeployEvent::CopyStarted => {
            ui.update_job(
                name,
                LiveProgress::Stage("copying closure".to_owned()),
                None,
            );
        }
        DeployEvent::CopyLine(line) => {
            let update = copy_tracker.ingest(line);
            ui.update_job(name, update.live, update.milestone.as_deref());
        }
        DeployEvent::Activating => {
            let stage = format!("activating ({operation})");
            ui.update_job(name, LiveProgress::Stage(stage.clone()), Some(&stage));
        }
        DeployEvent::ActivationState(state) => {
            ui.update_job(
                name,
                LiveProgress::Stage(format!("activating ({state})")),
                None,
            );
        }
        DeployEvent::WaitingForHost => {
            ui.update_job(
                name,
                LiveProgress::Stage("waiting for host…".to_owned()),
                None,
            );
        }
    }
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

fn node_label(count: usize) -> String {
    if count == 1 {
        "1 node".to_owned()
    } else {
        format!("{count} nodes")
    }
}
