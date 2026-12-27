use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::time::{sleep, Instant};
use uuid::Uuid;

use crate::models::{BuildResult, JobSpec, SystemType};
use crate::op::Operation;
use crate::process::{
    run_json_streaming_stderr, run_json_with_env, run_streaming_stderr, run_with_env,
};
use crate::ssh::{Connection, HostKeyPolicy, RunError};
use crate::ui::progress::extract_store_name;

/// Lifecycle events emitted while building closures.
#[derive(Debug, Clone, Copy)]
pub enum BuildLifecycle<'a> {
    /// Output was already valid in the local Nix store.
    Cached { name: &'a str, out_path: &'a str },
    /// A target node's toplevel derivation or substitution started.
    Started { name: &'a str, stage: &'a str },
    /// Dependency build/fetch or remote build stage activity.
    Activity(&'a str),
    /// A target node's closure finished building.
    Built { name: &'a str, out_path: &'a str },
}

/// Typed progress events emitted while copying and activating a closure on a target.
#[derive(Debug, Clone, Copy)]
pub enum DeployEvent<'a> {
    CopyStarted,
    CopyLine(&'a str),
    Activating,
    ActivationState(&'a str),
    WaitingForHost,
}

const INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(2);
const ACTIVATION_TIMEOUT: Duration = Duration::from_mins(5);

const NIX_ACT_BUILD: u64 = 105;
const NIX_ACT_SUBSTITUTE: u64 = 106;

/// Options controlling how closures are copied and activated on targets.
#[derive(Debug, Clone, Copy)]
pub struct DeployOptions {
    pub operation: Operation,
    pub host_key_policy: HostKeyPolicy,
    pub substitute_on_destination: bool,
}

/// Pre-established SSH `ControlMaster` connection plus the target's active
/// system profile store path (if readable).
pub struct PrewarmedTarget {
    pub connection: Connection,
    pub current_profile: Option<String>,
}

/// Open an SSH `ControlMaster` to `spec.target()` and inspect its active system
/// profile symlink while evaluation/building are running.
pub async fn prewarm_target(
    spec: &JobSpec,
    host_key_policy: HostKeyPolicy,
) -> Result<PrewarmedTarget> {
    let target = spec.target();
    let mut connection = Connection::connect(&target, host_key_policy).await?;
    let current_profile = query_current_profile(&mut connection, spec.system).await;
    Ok(PrewarmedTarget {
        connection,
        current_profile,
    })
}

fn system_profile_path(system: SystemType) -> &'static str {
    match system {
        SystemType::Nixos | SystemType::Darwin => "/nix/var/nix/profiles/system",
        SystemType::SystemManager => "/nix/var/nix/profiles/system-manager-profiles/system-manager",
    }
}

async fn query_current_profile(connection: &mut Connection, system: SystemType) -> Option<String> {
    let profile = system_profile_path(system);
    let stdout = connection.run("readlink", &["-f", profile]).await.ok()?;
    let resolved = String::from_utf8_lossy(&stdout).trim().to_owned();
    resolved.starts_with("/nix/store/").then_some(resolved)
}

/// Build all job derivations in a single batched pass, skipping outputs already
/// valid in the local Nix store and streaming per-job lifecycle callbacks as
/// each derivation progresses and finishes.
pub async fn build_closures<OnEvent>(
    jobs: &[(String, &JobSpec)],
    build_host: &str,
    host_key_policy: HostKeyPolicy,
    mut on_event: OnEvent,
) -> Result<HashMap<String, String>>
where
    OnEvent: FnMut(BuildLifecycle<'_>),
{
    let mut closures = HashMap::with_capacity(jobs.len());
    if jobs.is_empty() {
        return Ok(closures);
    }

    // Fast-path: only invoke `nix path-info` for store paths that actually exist on disk.
    let candidate_outputs: Vec<&str> = jobs
        .iter()
        .map(|(_, spec)| spec.out_path.as_str())
        .filter(|path| !path.is_empty() && Path::new(path).exists())
        .collect();
    let existing_outputs = existing_local_store_paths(&candidate_outputs).await;

    let mut pending_jobs = Vec::new();
    let mut unique_drvs = Vec::new();
    let mut seen_drvs = HashSet::new();

    for (name, spec) in jobs {
        if !spec.out_path.is_empty() && existing_outputs.contains(&spec.out_path) {
            closures.insert(name.clone(), spec.out_path.clone());
            on_event(BuildLifecycle::Cached {
                name,
                out_path: &spec.out_path,
            });
            continue;
        }

        if seen_drvs.insert(spec.drv_path.as_str()) {
            unique_drvs.push(spec.drv_path.clone());
        }
        pending_jobs.push((name.as_str(), *spec));
    }

    if pending_jobs.is_empty() {
        return Ok(closures);
    }

    let mut notified = HashSet::with_capacity(pending_jobs.len());
    let built_outputs = if build_host == "localhost" {
        build_local_closures_streaming(&unique_drvs, &pending_jobs, |event| match event {
            BuildLifecycle::Built { name, out_path } => {
                if notified.insert(name.to_owned()) {
                    on_event(BuildLifecycle::Built { name, out_path });
                }
            }
            other => on_event(other),
        })
        .await?
    } else {
        build_remote_closures(&unique_drvs, build_host, host_key_policy, &mut on_event).await?
    };

    for (name, spec) in pending_jobs {
        let output = built_outputs
            .get(&spec.drv_path)
            .with_context(|| format!("build result for {name} missing 'out' output"))?;
        closures.insert(name.to_owned(), output.clone());
        if notified.insert(name.to_owned()) {
            on_event(BuildLifecycle::Built {
                name,
                out_path: output,
            });
        }
    }

    Ok(closures)
}

async fn existing_local_store_paths(paths: &[&str]) -> HashSet<String> {
    if paths.is_empty() {
        return HashSet::new();
    }

    let mut unique_paths = Vec::with_capacity(paths.len());
    let mut seen = HashSet::with_capacity(paths.len());
    for &path in paths {
        if seen.insert(path) {
            unique_paths.push(path);
        }
    }

    let mut args = Vec::with_capacity(unique_paths.len() + 3);
    args.extend(["path-info", "--offline", "--json"]);
    args.extend(unique_paths);

    match run_with_env("nix", &args, &[]).await {
        Ok(stdout) => parse_valid_store_paths(&stdout).unwrap_or_default(),
        Err(error) => {
            log::debug!("local store path validity check skipped: {error:#}");
            HashSet::new()
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PathInfoJson {
    /// Modern Nix (`nix path-info --json`): map of store path to info object or `null`.
    NixMap(HashMap<String, Option<serde_json::Value>>),
    /// Lix (`nix path-info --json`): array of entries with `path` and optional `valid`.
    LixList(Vec<LixPathInfoEntry>),
}

#[derive(Deserialize)]
struct LixPathInfoEntry {
    path: String,
    #[serde(default = "default_true")]
    valid: bool,
}

fn default_true() -> bool {
    true
}

fn parse_valid_store_paths(json: &[u8]) -> Result<HashSet<String>> {
    match serde_json::from_slice::<PathInfoJson>(json)? {
        PathInfoJson::NixMap(map) => Ok(map
            .into_iter()
            .filter_map(|(path, info)| info.map(|_| path))
            .collect()),
        PathInfoJson::LixList(entries) => Ok(entries
            .into_iter()
            .filter_map(|entry| entry.valid.then_some(entry.path))
            .collect()),
    }
}

#[derive(Deserialize)]
struct NixInternalEvent {
    action: String,
    id: Option<u64>,
    #[serde(rename = "type")]
    activity_type: Option<u64>,
    #[serde(default)]
    fields: Vec<serde_json::Value>,
}

enum TrackedActivity {
    Drv(String),
    Out(String),
}

fn parse_nix_internal_event(line: &str) -> Option<NixInternalEvent> {
    let payload = line.strip_prefix("@nix ")?;
    serde_json::from_str(payload).ok()
}

fn drv_out_installables(drv_paths: &[String]) -> Vec<String> {
    drv_paths
        .iter()
        .map(|drv_path| format!("{drv_path}^out"))
        .collect()
}

async fn build_local_closures_streaming(
    drv_paths: &[String],
    pending_jobs: &[(&str, &JobSpec)],
    mut on_event: impl FnMut(BuildLifecycle<'_>),
) -> Result<HashMap<String, String>> {
    let mut jobs_by_drv: HashMap<&str, Vec<(&str, &str)>> = HashMap::with_capacity(drv_paths.len());
    let mut jobs_by_out: HashMap<&str, Vec<(&str, &str)>> =
        HashMap::with_capacity(pending_jobs.len());
    for &(name, spec) in pending_jobs {
        if !spec.out_path.is_empty() {
            jobs_by_drv
                .entry(spec.drv_path.as_str())
                .or_default()
                .push((name, spec.out_path.as_str()));
            jobs_by_out
                .entry(spec.out_path.as_str())
                .or_default()
                .push((name, spec.out_path.as_str()));
        }
    }

    let installables = drv_out_installables(drv_paths);
    let mut args = Vec::with_capacity(installables.len() + 5);
    args.extend([
        "build",
        "--no-link",
        "--json",
        "--log-format",
        "internal-json",
    ]);
    args.extend(installables.iter().map(String::as_str));

    let mut active_activities: HashMap<u64, TrackedActivity> = HashMap::new();

    let results: Vec<BuildResult> = run_json_streaming_stderr("nix", &args, &[], |line| {
        let Some(event) = parse_nix_internal_event(line) else {
            return;
        };
        let Some(id) = event.id else {
            return;
        };

        match event.action.as_str() {
            "start" => {
                let Some(path) = event.fields.first().and_then(serde_json::Value::as_str) else {
                    return;
                };
                match event.activity_type {
                    Some(NIX_ACT_BUILD) => {
                        if let Some(entries) = jobs_by_drv.get(path) {
                            active_activities.insert(id, TrackedActivity::Drv(path.to_owned()));
                            for &(name, _) in entries {
                                on_event(BuildLifecycle::Started {
                                    name,
                                    stage: "building derivation",
                                });
                            }
                        } else {
                            let label = format!("building {}", extract_store_name(path));
                            on_event(BuildLifecycle::Activity(&label));
                        }
                    }
                    Some(NIX_ACT_SUBSTITUTE) => {
                        if let Some(entries) = jobs_by_out.get(path) {
                            active_activities.insert(id, TrackedActivity::Out(path.to_owned()));
                            for &(name, _) in entries {
                                on_event(BuildLifecycle::Started {
                                    name,
                                    stage: "fetching from cache",
                                });
                            }
                        } else {
                            let label = format!("fetching {}", extract_store_name(path));
                            on_event(BuildLifecycle::Activity(&label));
                        }
                    }
                    _ => {}
                }
            }
            "stop" => {
                let Some(activity) = active_activities.remove(&id) else {
                    return;
                };
                let ready_jobs = match &activity {
                    TrackedActivity::Drv(drv) => jobs_by_drv.get(drv.as_str()),
                    TrackedActivity::Out(out) => jobs_by_out.get(out.as_str()),
                };
                if let Some(entries) = ready_jobs {
                    for &(name, out_path) in entries {
                        if Path::new(out_path).exists() {
                            on_event(BuildLifecycle::Built { name, out_path });
                        }
                    }
                }
            }
            _ => {}
        }
    })
    .await?;

    map_build_outputs(drv_paths, results)
}

async fn build_remote_closures(
    drv_paths: &[String],
    build_host: &str,
    host_key_policy: HostKeyPolicy,
    on_event: &mut impl FnMut(BuildLifecycle<'_>),
) -> Result<HashMap<String, String>> {
    let store = format!("ssh-ng://{build_host}");
    let nix_ssh_options = nix_ssh_options(host_key_policy);
    let nix_env = [("NIX_SSHOPTS", nix_ssh_options.as_str())];

    let copy_drvs_label = format!("copying derivations → {build_host}");
    on_event(BuildLifecycle::Activity(&copy_drvs_label));
    let mut copy_drvs_args = Vec::with_capacity(drv_paths.len() + 5);
    copy_drvs_args.extend(["copy", "--derivation", "--no-check-sigs", "--to", &store]);
    copy_drvs_args.extend(drv_paths.iter().map(String::as_str));

    run_with_env("nix", &copy_drvs_args, &nix_env)
        .await
        .with_context(|| format!("copy derivations to {build_host}"))?;

    let build_label = format!("building on {build_host}");
    on_event(BuildLifecycle::Activity(&build_label));
    let installables = drv_out_installables(drv_paths);
    let mut build_args = Vec::with_capacity(installables.len() + 5);
    build_args.extend(["build", "--no-link", "--json", "--store", &store]);
    build_args.extend(installables.iter().map(String::as_str));

    let results: Vec<BuildResult> = run_json_with_env("nix", &build_args, &nix_env)
        .await
        .with_context(|| format!("build on {build_host}"))?;
    let outputs = map_build_outputs(drv_paths, results)?;

    let copy_outputs_label = format!("fetching outputs ← {build_host}");
    on_event(BuildLifecycle::Activity(&copy_outputs_label));
    let mut unique_outputs = Vec::with_capacity(outputs.len());
    let mut seen_outputs = HashSet::with_capacity(outputs.len());
    for drv_path in drv_paths {
        let output = &outputs[drv_path];
        if seen_outputs.insert(output.as_str()) {
            unique_outputs.push(output.as_str());
        }
    }

    let mut copy_outputs_args = Vec::with_capacity(unique_outputs.len() + 4);
    copy_outputs_args.extend(["copy", "--from", &store, "--no-check-sigs"]);
    copy_outputs_args.extend(unique_outputs);

    run_with_env("nix", &copy_outputs_args, &nix_env)
        .await
        .with_context(|| format!("copy outputs from {build_host}"))?;

    Ok(outputs)
}

fn map_build_outputs(
    drv_paths: &[String],
    results: Vec<BuildResult>,
) -> Result<HashMap<String, String>> {
    let mut mapped = HashMap::with_capacity(drv_paths.len());

    for (index, result) in results.into_iter().enumerate() {
        let out = result
            .outputs
            .get("out")
            .cloned()
            .context("build result missing 'out' output")?;
        let key = match result.drv_path {
            Some(drv_path) => drv_path,
            None => drv_paths
                .get(index)
                .cloned()
                .context("build result count exceeded requested derivations")?,
        };
        mapped.insert(key, out);
    }

    for drv_path in drv_paths {
        if !mapped.contains_key(drv_path) {
            anyhow::bail!("build result missing entry for {drv_path}");
        }
    }

    Ok(mapped)
}

/// Copy `output_path` to `target`'s Nix store via `ssh-ng://`.
pub async fn copy_closure(
    output_path: &str,
    target: &str,
    host_key_policy: HostKeyPolicy,
    substitute_on_destination: bool,
    report: impl FnMut(&str),
) -> Result<()> {
    let nix_ssh_options = nix_ssh_options(host_key_policy);
    let nix_env = [("NIX_SSHOPTS", nix_ssh_options.as_str())];
    let remote_store = format!("ssh-ng://{target}");

    let mut args = vec!["copy", "--log-format", "raw"];
    if substitute_on_destination {
        args.push("--substitute-on-destination");
    }
    args.extend(["--to", &remote_store, output_path, "--no-check-sigs"]);

    run_streaming_stderr("nix", &args, &nix_env, report)
        .await
        .with_context(|| format!("copy to {target}"))?;

    Ok(())
}

/// Copy (if not already copied or already active on the target) and activate a
/// built closure on `spec.target()`.
pub async fn deploy_closure(
    spec: &JobSpec,
    output_path: &str,
    options: DeployOptions,
    prewarmed: Option<PrewarmedTarget>,
    already_copied: bool,
    mut report: impl FnMut(DeployEvent<'_>),
) -> Result<()> {
    let target = spec.target();
    let profile_already_set = prewarmed
        .as_ref()
        .and_then(|p| p.current_profile.as_deref())
        .is_some_and(|current| current == output_path);
    let need_copy = !already_copied && !profile_already_set;

    let mut connection = connect_and_copy(
        &target,
        output_path,
        options,
        prewarmed,
        need_copy,
        &mut report,
    )
    .await?;

    report(DeployEvent::Activating);
    let activation_unit = format!("blzrd-activate-{}", Uuid::new_v4().simple());
    let plan = activation_plan(
        spec,
        output_path,
        options.operation,
        &activation_unit,
        profile_already_set,
    )?;

    let uses_systemd_unit = matches!(
        (spec.system, options.operation),
        (
            SystemType::Nixos | SystemType::SystemManager,
            Operation::Switch
        )
    );

    let exec_result = match plan {
        ActivationPlan::Single(command) => {
            let args: Vec<_> = command.arguments.iter().map(String::as_str).collect();
            connection.run_classified(&command.program, &args).await
        }
        ActivationPlan::Shell(script) => connection.run_shell_classified(&script).await,
    };

    let activation_result = match exec_result {
        Ok(_) => Ok(()),
        Err(RunError::RemoteFailure(error)) => {
            Err(error).with_context(|| format!("activation on {target}"))
        }
        Err(RunError::Transport(error)) if uses_systemd_unit => {
            log::debug!(
                "SSH transport to {target} dropped during activation ({error:#}); polling {activation_unit}"
            );
            poll_activation(&mut connection, &target, &activation_unit, &mut report)
                .await
                .with_context(|| format!("activation on {target}"))
        }
        Err(RunError::Transport(error)) => {
            Err(error).with_context(|| format!("activation on {target}"))
        }
    };

    connection.close().await;
    activation_result
}

async fn connect_and_copy(
    target: &str,
    output_path: &str,
    options: DeployOptions,
    prewarmed: Option<PrewarmedTarget>,
    need_copy: bool,
    report: &mut impl FnMut(DeployEvent<'_>),
) -> Result<Connection> {
    if let Some(prewarmed) = prewarmed {
        if need_copy {
            report(DeployEvent::CopyStarted);
            copy_closure(
                output_path,
                target,
                options.host_key_policy,
                options.substitute_on_destination,
                |line| report(DeployEvent::CopyLine(line)),
            )
            .await?;
        }
        return Ok(prewarmed.connection);
    }

    // Overlap SSH handshake with `nix copy` when strict host-key checking is active.
    let ssh_connect_task =
        (need_copy && options.host_key_policy == HostKeyPolicy::Strict).then(|| {
            let target = target.to_owned();
            tokio::spawn(async move { Connection::connect(&target, options.host_key_policy).await })
        });

    if need_copy {
        report(DeployEvent::CopyStarted);
        let copy_result = copy_closure(
            output_path,
            target,
            options.host_key_policy,
            options.substitute_on_destination,
            |line| report(DeployEvent::CopyLine(line)),
        )
        .await;

        if let Err(error) = copy_result {
            if let Some(handle) = ssh_connect_task {
                handle.abort();
            }
            return Err(error);
        }
    }

    if let Some(handle) = ssh_connect_task {
        handle
            .await
            .context("SSH connection task panicked")?
            .with_context(|| format!("activation on {target}"))
    } else {
        Connection::connect(target, options.host_key_policy)
            .await
            .with_context(|| format!("activation on {target}"))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ActivationPlan {
    Single(RemoteCommand),
    Shell(String),
}

fn activation_plan(
    spec: &JobSpec,
    output_path: &str,
    operation: Operation,
    activation_unit: &str,
    profile_already_set: bool,
) -> Result<ActivationPlan> {
    if spec.system == SystemType::SystemManager {
        if operation == Operation::Boot {
            anyhow::bail!(
                "job {}: 'boot' is not a valid system-manager operation",
                spec.hostname
            );
        }
        let activate = root_command(
            spec,
            "systemd-run",
            vec![
                "--unit".to_owned(),
                activation_unit.to_owned(),
                "--remain-after-exit".to_owned(),
                "--property=Type=oneshot".to_owned(),
                "--".to_owned(),
                format!("{output_path}/bin/activate"),
            ],
        );
        if profile_already_set {
            return Ok(ActivationPlan::Single(activate));
        }
        let register = root_command(
            spec,
            &format!("{output_path}/bin/register-profile"),
            Vec::new(),
        );
        return Ok(ActivationPlan::Shell(join_shell_commands(&[
            register, activate,
        ])));
    }

    let activate = match (spec.system, operation) {
        (SystemType::SystemManager, _) => unreachable!("system-manager handled above"),
        (SystemType::Darwin, Operation::Switch) => {
            root_command(spec, &format!("{output_path}/activate"), Vec::new())
        }
        (SystemType::Darwin, Operation::Boot) => {
            anyhow::bail!(
                "job {}: 'boot' is not a valid darwin operation",
                spec.hostname
            );
        }
        (SystemType::Nixos, Operation::Switch) => root_command(
            spec,
            "/run/current-system/sw/bin/systemd-run",
            vec![
                "--unit".to_owned(),
                activation_unit.to_owned(),
                "--remain-after-exit".to_owned(),
                "--property=Type=oneshot".to_owned(),
                "--".to_owned(),
                format!("{output_path}/bin/switch-to-configuration"),
                operation.to_string(),
            ],
        ),
        (SystemType::Nixos, Operation::Boot) => root_command(
            spec,
            &format!("{output_path}/bin/switch-to-configuration"),
            vec![operation.to_string()],
        ),
    };

    if profile_already_set {
        return Ok(ActivationPlan::Single(activate));
    }

    Ok(ActivationPlan::Shell(profile_update_and_activate_script(
        spec,
        output_path,
        &activate,
    )))
}

/// Build a POSIX shell script that locates `nix-env` (supporting both
/// `/run/current-system/sw/bin/nix-env` and Determinate Nix's
/// `/nix/var/nix/profiles/default/bin/nix-env`), updates the system profile,
/// and runs the activation command.
fn profile_update_and_activate_script(
    spec: &JobSpec,
    output_path: &str,
    activate: &RemoteCommand,
) -> String {
    let sudo_prefix = if spec.user == "root" { "" } else { "sudo -n " };
    let quoted_output = shell_quote(output_path);
    let activate_cmd = format_shell_command(activate);

    format!(
        "if [ -x /run/current-system/sw/bin/nix-env ]; then \
            nix_env=/run/current-system/sw/bin/nix-env; \
         elif [ -x /nix/var/nix/profiles/default/bin/nix-env ]; then \
            nix_env=/nix/var/nix/profiles/default/bin/nix-env; \
         else \
            nix_env=nix-env; \
         fi && \
         {sudo_prefix}\"$nix_env\" -p /nix/var/nix/profiles/system --set {quoted_output} && \
         {activate_cmd}"
    )
}

fn format_shell_command(command: &RemoteCommand) -> String {
    std::iter::once(command.program.as_str())
        .chain(command.arguments.iter().map(String::as_str))
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

fn join_shell_commands(commands: &[RemoteCommand]) -> String {
    commands
        .iter()
        .map(format_shell_command)
        .collect::<Vec<_>>()
        .join(" && ")
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b':' | b'=')
        })
    {
        return arg.to_owned();
    }

    format!("'{}'", arg.replace('\'', "'\\''"))
}

async fn poll_activation(
    connection: &mut Connection,
    target: &str,
    unit: &str,
    report: &mut impl FnMut(DeployEvent<'_>),
) -> Result<()> {
    let mut sleep_duration = INITIAL_POLL_INTERVAL;
    let deadline = Instant::now() + ACTIVATION_TIMEOUT;
    let mut not_found_count = 0u8;

    loop {
        if Instant::now() >= deadline {
            anyhow::bail!("activation on {target}: timed out waiting for {unit} unit");
        }

        let result = connection
            .run_reconnecting(
                "systemctl",
                &[
                    "show",
                    "-p",
                    "LoadState",
                    "-p",
                    "SubState",
                    "-p",
                    "ExecMainStatus",
                    unit,
                ],
            )
            .await
            .ok();
        let state = result
            .as_deref()
            .map(parse_systemd_state)
            .unwrap_or_default();

        match (
            state.load_state.as_deref(),
            state.sub_state.as_deref(),
            state.exit_status.unwrap_or(0),
        ) {
            (_, Some("exited"), 0) => break,
            (_, Some("exited"), status) => {
                anyhow::bail!(
                    "activation on {target}: activation command exited with code {status}"
                );
            }
            (_, Some("failed"), _) => {
                anyhow::bail!(
                    "activation on {target}: unit failed (ExecMainStatus={})",
                    state.exit_status.unwrap_or(-1)
                );
            }
            (Some("not-found"), _, _) => {
                not_found_count += 1;
                if not_found_count >= 2 {
                    anyhow::bail!(
                        "activation on {target}: unit {unit} not found after SSH disconnect"
                    );
                }
                report(DeployEvent::WaitingForHost);
                sleep(sleep_duration).await;
                sleep_duration = (sleep_duration * 2).min(MAX_POLL_INTERVAL);
            }
            (_, sub_state, _) => {
                not_found_count = 0;
                if let Some(sub) = sub_state.filter(|value| !value.is_empty()) {
                    report(DeployEvent::ActivationState(sub));
                } else {
                    report(DeployEvent::WaitingForHost);
                }
                sleep(sleep_duration).await;
                sleep_duration = (sleep_duration * 2).min(MAX_POLL_INTERVAL);
            }
        }
    }

    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SystemdState {
    load_state: Option<String>,
    sub_state: Option<String>,
    exit_status: Option<i32>,
}

fn parse_systemd_state(output: &[u8]) -> SystemdState {
    let mut state = SystemdState::default();

    for line in String::from_utf8_lossy(output).lines() {
        if let Some(value) = line.strip_prefix("LoadState=") {
            state.load_state = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("SubState=") {
            state.sub_state = Some(value.trim().to_owned());
        } else if let Some(value) = line.strip_prefix("ExecMainStatus=") {
            state.exit_status = value.trim().parse().ok();
        }
    }

    state
}

fn nix_ssh_options(host_key_policy: HostKeyPolicy) -> String {
    let host_key_option = host_key_policy.nix_ssh_option();
    let defaults = format!(
        "{host_key_option} -oConnectTimeout=15 -oServerAliveInterval=10 -oServerAliveCountMax=3"
    );
    // OpenSSH uses the first value, so explicit NIX_SSHOPTS settings take precedence.
    match std::env::var("NIX_SSHOPTS") {
        Ok(existing) if !existing.trim().is_empty() => format!("{existing} {defaults}"),
        _ => defaults,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RemoteCommand {
    program: String,
    arguments: Vec<String>,
}

fn root_command(spec: &JobSpec, program: &str, arguments: Vec<String>) -> RemoteCommand {
    if spec.user == "root" {
        return RemoteCommand {
            program: program.to_owned(),
            arguments,
        };
    }

    let mut sudo_arguments = Vec::with_capacity(arguments.len() + 2);
    sudo_arguments.push("-n".to_owned());
    sudo_arguments.push(program.to_owned());
    sudo_arguments.extend(arguments);
    RemoteCommand {
        program: "sudo".to_owned(),
        arguments: sudo_arguments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(user: &str) -> JobSpec {
        JobSpec {
            hostname: "host".to_owned(),
            system: SystemType::Nixos,
            user: user.to_owned(),
            drv_path: "/nix/store/example.drv".to_owned(),
            out_path: "/nix/store/example".to_owned(),
        }
    }

    #[test]
    fn root_command_runs_directly_for_root() {
        let command = root_command(&job("root"), "activate", vec!["switch".to_owned()]);

        assert_eq!(command.program, "activate");
        assert_eq!(command.arguments, ["switch"]);
    }

    #[test]
    fn system_manager_registers_before_oneshot_activation() {
        for user in ["root", "deploy"] {
            let mut spec = job(user);
            spec.system = SystemType::SystemManager;
            let plan = activation_plan(
                &spec,
                "/nix/store/profile",
                Operation::Switch,
                "test-unit",
                false,
            )
            .unwrap();
            let prefix = if user == "root" { "" } else { "sudo -n " };
            assert_eq!(
                plan,
                ActivationPlan::Shell(format!(
                    "{prefix}/nix/store/profile/bin/register-profile && {prefix}systemd-run --unit test-unit --remain-after-exit --property=Type=oneshot -- /nix/store/profile/bin/activate"
                ))
            );
            assert!(activation_plan(
                &spec,
                "/nix/store/profile",
                Operation::Boot,
                "test-unit",
                false
            )
            .is_err());
        }
    }

    #[test]
    fn activation_plan_omits_profile_update_when_already_set() {
        let spec = job("root");
        let plan = activation_plan(
            &spec,
            "/nix/store/profile",
            Operation::Switch,
            "test-unit",
            true,
        )
        .unwrap();

        assert_eq!(
            plan,
            ActivationPlan::Single(RemoteCommand {
                program: "/run/current-system/sw/bin/systemd-run".to_owned(),
                arguments: vec![
                    "--unit".to_owned(),
                    "test-unit".to_owned(),
                    "--remain-after-exit".to_owned(),
                    "--property=Type=oneshot".to_owned(),
                    "--".to_owned(),
                    "/nix/store/profile/bin/switch-to-configuration".to_owned(),
                    "switch".to_owned(),
                ],
            })
        );
    }

    #[test]
    fn darwin_activation_plan_falls_back_to_default_profile_nix_env() {
        let mut spec = job("aly");
        spec.system = SystemType::Darwin;
        let plan = activation_plan(
            &spec,
            "/nix/store/darwin-system",
            Operation::Switch,
            "unused-unit",
            false,
        )
        .unwrap();

        let ActivationPlan::Shell(script) = plan else {
            panic!("expected shell activation plan");
        };
        assert!(script.contains("/run/current-system/sw/bin/nix-env"));
        assert!(script.contains("/nix/var/nix/profiles/default/bin/nix-env"));
        assert!(script.contains(
            "sudo -n \"$nix_env\" -p /nix/var/nix/profiles/system --set /nix/store/darwin-system"
        ));
        assert!(script.ends_with("&& sudo -n /nix/store/darwin-system/activate"));
    }

    #[test]
    fn root_command_uses_noninteractive_sudo_for_other_users() {
        let command = root_command(&job("deploy"), "activate", vec!["switch".to_owned()]);

        assert_eq!(command.program, "sudo");
        assert_eq!(command.arguments, ["-n", "activate", "switch"]);
    }

    #[test]
    fn shell_quote_handles_safe_and_special_arguments() {
        assert_eq!(shell_quote("/nix/store/abc-nixos"), "/nix/store/abc-nixos");
        assert_eq!(
            shell_quote("--property=Type=oneshot"),
            "--property=Type=oneshot"
        );
        assert_eq!(shell_quote("hello world"), "'hello world'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn nixos_activation_plan_resolves_nix_env_and_chains_systemd_run() {
        let plan = activation_plan(
            &job("root"),
            "/nix/store/profile",
            Operation::Switch,
            "unit-1",
            false,
        )
        .unwrap();

        let ActivationPlan::Shell(script) = plan else {
            panic!("expected shell activation plan");
        };
        assert!(script.contains("/run/current-system/sw/bin/nix-env"));
        assert!(script.contains("/nix/var/nix/profiles/default/bin/nix-env"));
        assert!(script.contains(
            "\"$nix_env\" -p /nix/var/nix/profiles/system --set /nix/store/profile && /run/current-system/sw/bin/systemd-run --unit unit-1 --remain-after-exit --property=Type=oneshot -- /nix/store/profile/bin/switch-to-configuration switch"
        ));
    }

    #[test]
    fn parse_valid_store_paths_handles_nix_map_format() {
        let json = br#"{
            "/nix/store/missing": null,
            "/nix/store/present": {"narSize": 120}
        }"#;
        let valid = parse_valid_store_paths(json).unwrap();

        assert!(valid.contains("/nix/store/present"));
        assert!(!valid.contains("/nix/store/missing"));
    }

    #[test]
    fn parse_valid_store_paths_handles_lix_array_format() {
        let json = br#"[
            {"path": "/nix/store/missing", "valid": false},
            {"path": "/nix/store/present", "valid": true}
        ]"#;
        let valid = parse_valid_store_paths(json).unwrap();

        assert!(valid.contains("/nix/store/present"));
        assert!(!valid.contains("/nix/store/missing"));
    }

    #[test]
    fn parse_nix_internal_event_decodes_build_start_and_stop() {
        let start = parse_nix_internal_event(
            r#"@nix {"action":"start","fields":["/nix/store/a.drv","",1,1],"id":42,"type":105}"#,
        )
        .unwrap();
        assert_eq!(start.action, "start");
        assert_eq!(start.id, Some(42));
        assert_eq!(start.activity_type, Some(NIX_ACT_BUILD));
        assert_eq!(
            start.fields.first().and_then(serde_json::Value::as_str),
            Some("/nix/store/a.drv")
        );

        let stop = parse_nix_internal_event(r#"@nix {"action":"stop","id":42}"#).unwrap();
        assert_eq!(stop.action, "stop");
        assert_eq!(stop.id, Some(42));
        assert!(parse_nix_internal_event("plain stderr line").is_none());
    }

    #[test]
    fn map_build_outputs_matches_by_drv_path_and_positional_fallback() {
        let drvs = vec!["/nix/store/a.drv".to_owned(), "/nix/store/b.drv".to_owned()];
        let results = vec![
            BuildResult {
                drv_path: Some("/nix/store/b.drv".to_owned()),
                outputs: HashMap::from([("out".to_owned(), "/nix/store/b".to_owned())]),
            },
            BuildResult {
                drv_path: Some("/nix/store/a.drv".to_owned()),
                outputs: HashMap::from([("out".to_owned(), "/nix/store/a".to_owned())]),
            },
        ];

        let mapped = map_build_outputs(&drvs, results).unwrap();
        assert_eq!(mapped["/nix/store/a.drv"], "/nix/store/a");
        assert_eq!(mapped["/nix/store/b.drv"], "/nix/store/b");

        let positional = vec![
            BuildResult {
                drv_path: None,
                outputs: HashMap::from([("out".to_owned(), "/nix/store/a".to_owned())]),
            },
            BuildResult {
                drv_path: None,
                outputs: HashMap::from([("out".to_owned(), "/nix/store/b".to_owned())]),
            },
        ];
        let mapped = map_build_outputs(&drvs, positional).unwrap();
        assert_eq!(mapped["/nix/store/a.drv"], "/nix/store/a");
        assert_eq!(mapped["/nix/store/b.drv"], "/nix/store/b");
    }

    #[test]
    fn parse_systemd_state_extracts_load_sub_state_and_exit_status() {
        let output = b"LoadState=loaded\nSubState=exited\nExecMainStatus=0\n";
        assert_eq!(
            parse_systemd_state(output),
            SystemdState {
                load_state: Some("loaded".to_owned()),
                sub_state: Some("exited".to_owned()),
                exit_status: Some(0),
            }
        );
    }
}
