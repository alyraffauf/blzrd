use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::models::{JobSpec, NixEvalJobsResult, NodeMetadata, SystemType};
use crate::process::run_json_lines;

const SELECT_METADATA: &str = "output: output.blzrdMetadata";
const MIB_PER_EVAL_WORKER: u64 = 2048;
const NON_LINUX_DEFAULT_MAX_WORKERS: usize = 8;

/// Evaluated deployment specs plus any unknown `--skip` node names.
#[derive(Debug)]
pub struct EvalResult {
    pub jobs: HashMap<String, JobSpec>,
    pub unknown_skips: Vec<String>,
}

/// Evaluate the flake's `blzrd.nodes` in parallel and stream completed jobs.
pub async fn eval_deployments<OnJobCompleted>(
    cfg: &str,
    selected_nodes: &[String],
    skipped_nodes: &[String],
    eval_workers: Option<usize>,
    mut on_job_completed: OnJobCompleted,
) -> Result<EvalResult>
where
    OnJobCompleted: FnMut(&str, &JobSpec),
{
    let flake_reference = format!("{cfg}#blzrd.nodes");
    let gc_roots_dir = gc_roots_dir()?;
    let gc_roots_dir_str = gc_roots_dir.to_string_lossy().into_owned();
    let deployment_selector = deployment_selector(selected_nodes, skipped_nodes);
    let workers = resolve_eval_workers(eval_workers, selected_nodes, skipped_nodes).to_string();

    let mut jobs = HashMap::new();
    let mut unknown_skips = None;

    run_json_lines(
        "nix-eval-jobs",
        &[
            "--workers",
            &workers,
            "--gc-roots-dir",
            &gc_roots_dir_str,
            "--force-recurse",
            "--flake",
            &flake_reference,
            "--select",
            &deployment_selector,
            "--apply",
            SELECT_METADATA,
        ],
        |result: NixEvalJobsResult| {
            let (name, spec, node_unknown_skips) = job_spec_from_eval_result(result)?;
            if unknown_skips.is_none() && !node_unknown_skips.is_empty() {
                unknown_skips = Some(node_unknown_skips);
            }
            on_job_completed(&name, &spec);
            jobs.insert(name, spec);
            Ok(())
        },
    )
    .await?;

    Ok(EvalResult {
        jobs,
        unknown_skips: unknown_skips.unwrap_or_default(),
    })
}

fn resolve_eval_workers(
    override_workers: Option<usize>,
    selected_nodes: &[String],
    skipped_nodes: &[String],
) -> usize {
    let base = match override_workers {
        Some(workers) => workers.max(1),
        None => {
            let cpus = std::thread::available_parallelism()
                .map(NonZeroUsize::get)
                .unwrap_or(1);
            default_eval_workers(cpus, available_ram_mib())
        }
    };

    if selected_nodes.is_empty() {
        return base;
    }

    let effective_selected = selected_nodes
        .iter()
        .filter(|name| !skipped_nodes.iter().any(|skipped| skipped == *name))
        .count();
    if effective_selected == 0 {
        1
    } else {
        base.min(effective_selected)
    }
}

fn default_eval_workers(cpus: usize, available_ram_mib: Option<u64>) -> usize {
    let cpus = cpus.max(1);
    match available_ram_mib {
        Some(ram_mib) => {
            let ram_cap =
                usize::try_from((ram_mib / MIB_PER_EVAL_WORKER).max(1)).unwrap_or(usize::MAX);
            cpus.min(ram_cap).max(1)
        }
        None => cpus.clamp(1, NON_LINUX_DEFAULT_MAX_WORKERS),
    }
}

fn available_ram_mib() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo_available_mib(&meminfo)
}

fn parse_meminfo_available_mib(meminfo: &str) -> Option<u64> {
    let mut mem_available_kib = None;
    let mut mem_total_kib = None;

    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            mem_available_kib = parse_meminfo_kib(rest);
        } else if let Some(rest) = line.strip_prefix("MemTotal:") {
            mem_total_kib = parse_meminfo_kib(rest);
        }
    }

    mem_available_kib.or(mem_total_kib).map(|kib| kib / 1024)
}

fn parse_meminfo_kib(value: &str) -> Option<u64> {
    value.split_whitespace().next()?.parse().ok()
}

fn serialize_nix_string_list(items: &[String]) -> String {
    items
        .iter()
        .map(|name| serde_json::to_string(name).expect("node names must serialize as JSON"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn deployment_selector(selected_nodes: &[String], skipped_nodes: &[String]) -> String {
    let serialized_selected = serialize_nix_string_list(selected_nodes);
    let serialized_skipped = serialize_nix_string_list(skipped_nodes);

    format!(
        r#"
nodes:
let
  selectedNames = [ {serialized_selected} ];
  skippedNames = [ {serialized_skipped} ];
  missingNodes = builtins.filter (name: !(builtins.hasAttr name nodes)) selectedNames;
  unknownSkips = builtins.filter (name: !(builtins.hasAttr name nodes)) skippedNames;
  requestedNodes = builtins.listToAttrs (
    map (name: {{ inherit name; value = null; }}) selectedNames
  );
  selectedNodes =
    if selectedNames == [ ]
    then nodes
    else builtins.intersectAttrs requestedNodes nodes;
  nodesToDeploy = builtins.removeAttrs selectedNodes skippedNames;
in
if missingNodes != [ ]
then throw "node '${{builtins.head missingNodes}}' not found in flake"
else
  builtins.mapAttrs (_: node:
    node.output // {{
      blzrdMetadata = {{
        hostname = node.hostname or null;
        type = node.type or "";
        user = node.user or "";
        inherit unknownSkips;
      }};
    }}
  ) nodesToDeploy
"#
    )
}

fn gc_roots_dir() -> Result<PathBuf> {
    let cache_home = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| {
            let home =
                std::env::var("HOME").expect("HOME must be set if XDG_CACHE_HOME is not set");
            format!("{home}/.cache")
        });
    let gc_roots_dir = PathBuf::from(cache_home).join("blzrd");

    std::fs::create_dir_all(&gc_roots_dir)
        .with_context(|| format!("failed to create gc-roots dir {}", gc_roots_dir.display()))?;

    Ok(gc_roots_dir)
}

fn job_spec_from_eval_result(result: NixEvalJobsResult) -> Result<(String, JobSpec, Vec<String>)> {
    if let Some(error) = &result.error {
        anyhow::bail!("job {}: {error}", result.attr);
    }

    let attr_path = result
        .attr_path
        .as_ref()
        .with_context(|| format!("job {}: missing attr_path", result.attr))?;
    if attr_path.len() != 1 {
        anyhow::bail!("job {}: malformed attr_path: {attr_path:?}", result.attr);
    }
    let name = attr_path[0].clone();

    let outputs = result
        .outputs
        .as_ref()
        .with_context(|| format!("job {name}: missing outputs"))?;
    let out_path = outputs
        .get("out")
        .with_context(|| format!("job {name}: missing 'out' output"))?
        .clone();

    let metadata = result.extra_value.unwrap_or_default();
    let hostname = metadata.hostname_or_name(&name);
    let user = metadata.user();
    let system = metadata.system_type(&name, result.system.as_deref())?;
    let drv_path = result.drv_path.unwrap_or_default();

    if user.is_empty() {
        anyhow::bail!("job {name}: missing user");
    }

    Ok((
        name,
        JobSpec {
            hostname,
            system,
            user,
            drv_path,
            out_path,
        },
        metadata.unknown_skips,
    ))
}

fn infer_system_type(name: &str, system: Option<&str>) -> Result<String> {
    let system = system.unwrap_or_default();
    if system.contains("darwin") {
        Ok("darwin".to_string())
    } else if system.contains("linux") {
        Ok("nixos".to_string())
    } else {
        anyhow::bail!("job {name}: unknown system type: {system}");
    }
}

impl NodeMetadata {
    fn hostname_or_name(&self, name: &str) -> String {
        self.hostname
            .as_deref()
            .filter(|hostname| !hostname.is_empty())
            .unwrap_or(name)
            .to_owned()
    }

    fn user(&self) -> String {
        self.user.clone().unwrap_or_default()
    }

    fn system_type(&self, name: &str, system: Option<&str>) -> Result<SystemType> {
        let configured_type = self
            .type_name
            .as_deref()
            .filter(|type_name| !type_name.is_empty())
            .map(str::to_owned);
        let type_name = match configured_type {
            Some(type_name) => type_name,
            None => infer_system_type(name, system)?,
        };

        SystemType::parse(&type_name).map_err(|error| anyhow::anyhow!("job {name}: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_manager_requires_explicit_backend_on_linux() {
        let metadata = NodeMetadata {
            type_name: Some("system-manager".into()),
            ..Default::default()
        };
        assert_eq!(
            metadata
                .system_type("server", Some("x86_64-linux"))
                .unwrap(),
            SystemType::SystemManager
        );
        assert_eq!(SystemType::SystemManager.to_string(), "system-manager");
        assert_eq!(
            NodeMetadata::default()
                .system_type("server", Some("x86_64-linux"))
                .unwrap(),
            SystemType::Nixos
        );
    }

    #[test]
    fn deployment_selector_quotes_selected_and_skipped_node_names() {
        let selector = deployment_selector(
            &["mauville".to_string(), "quoted\"node".to_string()],
            &["skip\"me".to_string()],
        );

        assert!(selector.contains(r#"selectedNames = [ "mauville" "quoted\"node" ];"#));
        assert!(selector.contains(r#"skippedNames = [ "skip\"me" ];"#));
        assert!(selector.contains("builtins.removeAttrs selectedNodes skippedNames"));
    }

    #[test]
    fn job_spec_from_eval_result_uses_embedded_metadata_and_out_path() {
        let result = NixEvalJobsResult {
            attr: "mauville".to_string(),
            attr_path: Some(vec!["mauville".to_string()]),
            drv_path: Some("/nix/store/mauville.drv".to_string()),
            error: None,
            extra_value: Some(NodeMetadata {
                hostname: None,
                type_name: Some("nixos".to_string()),
                user: Some("root".to_string()),
                unknown_skips: vec!["ghost".to_string()],
            }),
            outputs: Some(HashMap::from([(
                "out".to_string(),
                "/nix/store/mauville".to_string(),
            )])),
            system: Some("x86_64-linux".to_string()),
        };

        let (name, mauville, unknown_skips) = job_spec_from_eval_result(result).unwrap();

        assert_eq!(name, "mauville");
        assert_eq!(mauville.hostname, "mauville");
        assert_eq!(mauville.system, SystemType::Nixos);
        assert_eq!(mauville.user, "root");
        assert_eq!(mauville.drv_path, "/nix/store/mauville.drv");
        assert_eq!(mauville.out_path, "/nix/store/mauville");
        assert_eq!(unknown_skips, ["ghost"]);
    }

    #[test]
    fn node_metadata_accepts_a_null_hostname() {
        let metadata: NodeMetadata =
            serde_json::from_str(r#"{"hostname":null,"type":"nixos","user":"root"}"#).unwrap();

        assert_eq!(metadata.hostname_or_name("jubilife"), "jubilife");
        assert_eq!(metadata.user(), "root");
        assert!(metadata.unknown_skips.is_empty());
    }

    #[test]
    fn parse_meminfo_prefers_mem_available_and_falls_back_to_mem_total() {
        let meminfo = "MemTotal:       32768000 kB\nMemFree:         1000000 kB\nMemAvailable:   16384000 kB\n";
        assert_eq!(parse_meminfo_available_mib(meminfo), Some(16000));

        let total_only = "MemTotal:        8192000 kB\n";
        assert_eq!(parse_meminfo_available_mib(total_only), Some(8000));
    }

    #[test]
    fn default_eval_workers_respects_cpus_and_ram() {
        assert_eq!(default_eval_workers(16, Some(65536)), 16);
        assert_eq!(default_eval_workers(16, Some(8192)), 4);
        assert_eq!(default_eval_workers(16, Some(1024)), 1);
        assert_eq!(default_eval_workers(16, None), 8);
        assert_eq!(default_eval_workers(4, None), 4);
    }

    #[test]
    fn resolve_eval_workers_caps_by_effective_selected_nodes() {
        assert_eq!(
            resolve_eval_workers(Some(8), &["a".into(), "b".into()], &[]),
            2
        );
        assert_eq!(
            resolve_eval_workers(Some(8), &["a".into(), "b".into()], &["b".into()]),
            1
        );
        assert_eq!(resolve_eval_workers(Some(8), &[], &[]), 8);
    }
}
