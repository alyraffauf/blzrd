use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use crate::models::{BuildResult, JobSpec, SystemType};
use crate::op::Operation;
use crate::process::{run_json, run_json_with_env, run_streaming_stderr, run_with_env};
use crate::ssh::{Connection, HostKeyPolicy, RunError};

const INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(2);
const ACTIVATION_TIMEOUT: Duration = Duration::from_mins(5);

/// Build all job derivations in a single batched pass, skipping outputs that are
/// already valid in the local Nix store.
pub async fn build_closures<OnJobBuilt>(
    jobs: &[(String, &JobSpec)],
    build_host: &str,
    host_key_policy: HostKeyPolicy,
    mut on_job_built: OnJobBuilt,
) -> Result<HashMap<String, String>>
where
    OnJobBuilt: FnMut(&str),
{
    let mut closures = HashMap::with_capacity(jobs.len());
    if jobs.is_empty() {
        return Ok(closures);
    }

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
            on_job_built(name);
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

    let built_outputs = if build_host == "localhost" {
        build_local_closures(&unique_drvs).await?
    } else {
        build_remote_closures(&unique_drvs, build_host, host_key_policy).await?
    };

    for (name, spec) in pending_jobs {
        let output = built_outputs
            .get(&spec.drv_path)
            .with_context(|| format!("build result for {name} missing 'out' output"))?;
        closures.insert(name.to_owned(), output.clone());
        on_job_built(name);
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

fn drv_out_installables(drv_paths: &[String]) -> Vec<String> {
    drv_paths
        .iter()
        .map(|drv_path| format!("{drv_path}^out"))
        .collect()
}

async fn build_local_closures(drv_paths: &[String]) -> Result<HashMap<String, String>> {
    let installables = drv_out_installables(drv_paths);
    let mut args = Vec::with_capacity(installables.len() + 3);
    args.extend(["build", "--no-link", "--json"]);
    args.extend(installables.iter().map(String::as_str));

    let results: Vec<BuildResult> = run_json("nix", &args).await?;
    map_build_outputs(drv_paths, results)
}

async fn build_remote_closures(
    drv_paths: &[String],
    build_host: &str,
    host_key_policy: HostKeyPolicy,
) -> Result<HashMap<String, String>> {
    let store = format!("ssh-ng://{build_host}");
    let nix_ssh_options = nix_ssh_options(host_key_policy);
    let nix_env = [("NIX_SSHOPTS", nix_ssh_options.as_str())];

    let mut copy_drvs_args = Vec::with_capacity(drv_paths.len() + 5);
    copy_drvs_args.extend(["copy", "--derivation", "--no-check-sigs", "--to", &store]);
    copy_drvs_args.extend(drv_paths.iter().map(String::as_str));

    run_with_env("nix", &copy_drvs_args, &nix_env)
        .await
        .with_context(|| format!("copy derivations to {build_host}"))?;

    let installables = drv_out_installables(drv_paths);
    let mut build_args = Vec::with_capacity(installables.len() + 5);
    build_args.extend(["build", "--no-link", "--json", "--store", &store]);
    build_args.extend(installables.iter().map(String::as_str));

    let results: Vec<BuildResult> = run_json_with_env("nix", &build_args, &nix_env)
        .await
        .with_context(|| format!("build on {build_host}"))?;
    let outputs = map_build_outputs(drv_paths, results)?;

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

pub async fn deploy_closure(
    spec: &JobSpec,
    output_path: &str,
    operation: Operation,
    host_key_policy: HostKeyPolicy,
    substitute_on_destination: bool,
    mut report: impl FnMut(&str),
) -> Result<()> {
    let target = spec.target();
    report("Copying closure");

    // Overlap the SSH ControlMaster handshake with `nix copy` when host-key
    // checking is strict (no writes to `known_hosts` to race on).
    let ssh_connect_task = (host_key_policy == HostKeyPolicy::Strict).then(|| {
        let target = target.clone();
        tokio::spawn(async move { Connection::connect(&target, host_key_policy).await })
    });

    let copy_result = copy_closure(
        output_path,
        &target,
        host_key_policy,
        substitute_on_destination,
        &mut report,
    )
    .await;

    if let Err(error) = copy_result {
        if let Some(handle) = ssh_connect_task {
            handle.abort();
        }
        return Err(error);
    }

    let mut connection = match ssh_connect_task {
        Some(handle) => handle
            .await
            .context("SSH connection task panicked")?
            .with_context(|| format!("activation on {target}"))?,
        None => Connection::connect(&target, host_key_policy)
            .await
            .with_context(|| format!("activation on {target}"))?,
    };

    report("Activating");
    let activation_unit = format!("blzrd-activate-{}", Uuid::new_v4().simple());
    let commands = activation_commands(spec, output_path, operation, &activation_unit)?;

    let uses_systemd_unit = matches!(
        (spec.system, operation),
        (
            SystemType::Nixos | SystemType::SystemManager,
            Operation::Switch
        )
    );

    let exec_result = match commands.as_slice() {
        [single] => {
            let args: Vec<_> = single.arguments.iter().map(String::as_str).collect();
            connection.run_classified(&single.program, &args).await
        }
        many => {
            let script = join_shell_commands(many);
            connection.run_shell_classified(&script).await
        }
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
            poll_activation(&mut connection, &target, &activation_unit)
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

async fn copy_closure(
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

fn activation_commands(
    spec: &JobSpec,
    output_path: &str,
    operation: Operation,
    activation_unit: &str,
) -> Result<Vec<RemoteCommand>> {
    if spec.system == SystemType::SystemManager {
        if operation == Operation::Boot {
            anyhow::bail!(
                "job {}: 'boot' is not a valid system-manager operation",
                spec.hostname
            );
        }
        return Ok(vec![
            root_command(
                spec,
                &format!("{output_path}/bin/register-profile"),
                Vec::new(),
            ),
            root_command(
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
            ),
        ]);
    }

    let update_profile = root_command(
        spec,
        "/run/current-system/sw/bin/nix-env",
        vec![
            "-p".to_owned(),
            "/nix/var/nix/profiles/system".to_owned(),
            "--set".to_owned(),
            output_path.to_owned(),
        ],
    );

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

    Ok(vec![update_profile, activate])
}

fn join_shell_commands(commands: &[RemoteCommand]) -> String {
    commands
        .iter()
        .map(|command| {
            std::iter::once(command.program.as_str())
                .chain(command.arguments.iter().map(String::as_str))
                .map(shell_quote)
                .collect::<Vec<_>>()
                .join(" ")
        })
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

async fn poll_activation(connection: &mut Connection, target: &str, unit: &str) -> Result<()> {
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
                sleep(sleep_duration).await;
                sleep_duration = (sleep_duration * 2).min(MAX_POLL_INTERVAL);
            }
            _ => {
                not_found_count = 0;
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
    fn system_manager_registers_before_detached_activation() {
        for user in ["root", "deploy"] {
            let mut spec = job(user);
            spec.system = SystemType::SystemManager;
            let commands =
                activation_commands(&spec, "/nix/store/profile", Operation::Switch, "test-unit")
                    .unwrap();
            let expected = [
                vec!["/nix/store/profile/bin/register-profile"],
                vec![
                    "systemd-run",
                    "--unit",
                    "test-unit",
                    "--remain-after-exit",
                    "--property=Type=oneshot",
                    "--",
                    "/nix/store/profile/bin/activate",
                ],
            ];
            assert_eq!(commands.len(), expected.len());
            for (command, expected) in commands.iter().zip(expected) {
                let actual: Vec<_> = std::iter::once(command.program.as_str())
                    .chain(command.arguments.iter().map(String::as_str))
                    .collect();
                let expected: Vec<_> = if user == "root" {
                    expected
                } else {
                    [vec!["sudo", "-n"], expected].concat()
                };
                assert_eq!(actual, expected);
            }
            assert!(
                activation_commands(&spec, "/nix/store/profile", Operation::Boot, "test-unit")
                    .is_err()
            );
        }
    }

    #[test]
    fn root_command_uses_noninteractive_sudo_for_other_users() {
        let command = root_command(&job("deploy"), "activate", vec!["switch".to_owned()]);

        assert_eq!(command.program, "sudo");
        assert_eq!(command.arguments, ["-n", "activate", "switch"]);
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
    fn join_shell_commands_chains_with_and() {
        let commands = activation_commands(
            &job("root"),
            "/nix/store/profile",
            Operation::Switch,
            "unit-1",
        )
        .unwrap();
        let joined = join_shell_commands(&commands);

        assert_eq!(
            joined,
            "/run/current-system/sw/bin/nix-env -p /nix/var/nix/profiles/system --set /nix/store/profile && /run/current-system/sw/bin/systemd-run --unit unit-1 --remain-after-exit --property=Type=oneshot -- /nix/store/profile/bin/switch-to-configuration switch"
        );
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
