use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::models::{JobSpec, NixEvalJobsResult, NodeMetadata, SystemType};
use crate::process::run_json_lines;

const SELECT_METADATA: &str = "output: output.blzrdMetadata";
const MIB_PER_EVAL_WORKER: u64 = 2048;
const NON_LINUX_DEFAULT_MAX_WORKERS: usize = 8;
const RUN_DIR_PREFIX: &str = "run-";
const STAGING_DIR_PREFIX: &str = ".staging-";
const LOCK_FILE_NAME: &str = ".lock";
const UNLOCKED_ORPHAN_GRACE_PERIOD: Duration = Duration::from_secs(60);

/// Owns a per-run Nix GC roots directory and removes it on drop.
#[derive(Debug)]
#[must_use]
pub struct GcRootsGuard {
    path: PathBuf,
    // Held until after `Drop::drop` removes `path` so concurrent `blzrd` runs
    // never reclaim an active run directory regardless of run duration.
    _lock: File,
}

impl GcRootsGuard {
    /// Return the path of this run's GC roots directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for GcRootsGuard {
    fn drop(&mut self) {
        // Any leftover recreated by a dying eval worker on Ctrl+C is reclaimed
        // on the next startup.
        remove_gc_roots_dir(&self.path);
    }
}

/// Evaluated deployment specs, any unknown `--skip` node names, and the
/// per-run GC roots guard that keeps evaluated `.drv`s alive until dropped.
#[derive(Debug)]
pub struct EvalResult {
    pub jobs: HashMap<String, JobSpec>,
    pub unknown_skips: Vec<String>,
    pub gc_roots: GcRootsGuard,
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
    let gc_roots = prepare_gc_roots_dir(&gc_roots_base_dir()?)?;
    let gc_roots_dir_str = gc_roots.path().to_str().with_context(|| {
        format!(
            "gc-roots dir path is not valid UTF-8: {}",
            gc_roots.path().display()
        )
    })?;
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
            gc_roots_dir_str,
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
        gc_roots,
    })
}

fn resolve_eval_workers(
    override_workers: Option<usize>,
    selected_nodes: &[String],
    skipped_nodes: &[String],
) -> usize {
    let base = if let Some(workers) = override_workers {
        workers.max(1)
    } else {
        let cpus = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        default_eval_workers(cpus, available_ram_mib())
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

fn gc_roots_base_dir() -> Result<PathBuf> {
    // Per the XDG Base Directory spec, ignore relative XDG_CACHE_HOME values
    // (relative paths also break Nix indirect GC root targets).
    let cache_home = if let Some(path) =
        std::env::var_os("XDG_CACHE_HOME").filter(|path| Path::new(path).is_absolute())
    {
        PathBuf::from(path)
    } else {
        let home = std::env::var_os("HOME")
            .filter(|path| !path.is_empty())
            .context("HOME must be set if XDG_CACHE_HOME is not set")?;
        PathBuf::from(home).join(".cache")
    };
    Ok(cache_home.join("blzrd"))
}

fn ensure_gc_roots_base_dir(base_dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(base_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!(
                "refusing to use symlink as gc-roots dir: {}",
                base_dir.display()
            );
        }
        Ok(metadata) if !metadata.file_type().is_dir() => {
            anyhow::bail!(
                "gc-roots path exists and is not a directory: {}",
                base_dir.display()
            );
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(base_dir)
                .with_context(|| format!("failed to create gc-roots dir {}", base_dir.display()))
        }
        Err(error) => Err(error)
            .with_context(|| format!("failed to inspect gc-roots dir {}", base_dir.display())),
    }
}

fn prepare_gc_roots_dir(base_dir: &Path) -> Result<GcRootsGuard> {
    prepare_gc_roots_dir_at(base_dir, SystemTime::now())
}

fn prepare_gc_roots_dir_at(base_dir: &Path, now: SystemTime) -> Result<GcRootsGuard> {
    ensure_gc_roots_base_dir(base_dir)?;
    cleanup_stale_gc_roots(base_dir, now);

    let run_id = format!("{}-{}", std::process::id(), Uuid::new_v4().simple());
    let staging_dir = base_dir.join(format!("{STAGING_DIR_PREFIX}{run_id}"));
    let run_dir = base_dir.join(format!("{RUN_DIR_PREFIX}{run_id}"));

    std::fs::create_dir(&staging_dir)
        .with_context(|| format!("failed to create gc-roots dir {}", staging_dir.display()))?;

    let lock = match lock_and_publish_run_dir(&staging_dir, &run_dir) {
        Ok(lock) => lock,
        Err(error) => {
            remove_gc_roots_dir(&staging_dir);
            return Err(error);
        }
    };

    Ok(GcRootsGuard {
        path: run_dir,
        _lock: lock,
    })
}

fn lock_and_publish_run_dir(staging_dir: &Path, run_dir: &Path) -> Result<File> {
    let lock_path = staging_dir.join(LOCK_FILE_NAME);
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .with_context(|| format!("failed to create gc-roots lock {}", lock_path.display()))?;
    lock_file
        .try_lock()
        .map_err(|error| anyhow::anyhow!("failed to lock {}: {error}", lock_path.display()))?;
    // Publish the directory only after the exclusive lock is held so concurrent
    // startups never observe an unlocked run directory.
    std::fs::rename(staging_dir, run_dir).with_context(|| {
        format!(
            "failed to publish gc-roots dir {} -> {}",
            staging_dir.display(),
            run_dir.display()
        )
    })?;
    Ok(lock_file)
}

fn cleanup_stale_gc_roots(base_dir: &Path, now: SystemTime) {
    let entries = match std::fs::read_dir(base_dir) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!(
                "failed to read gc-roots dir {} for stale cleanup: {error}",
                base_dir.display()
            );
            return;
        }
    };

    for entry in entries.flatten() {
        cleanup_stale_entry(&entry, now);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedDirKind {
    Run,
    Staging,
}

fn cleanup_stale_entry(entry: &std::fs::DirEntry, now: SystemTime) {
    let Ok(file_type) = entry.file_type() else {
        return;
    };
    let path = entry.path();

    // Unlink legacy top-level Nix store symlinks (including dangling ones)
    // without following them or touching unrelated symlinks.
    if file_type.is_symlink() {
        if is_legacy_nix_gc_root_symlink(&path) {
            remove_stale_symlink(&path);
        }
        return;
    }

    if !file_type.is_dir() {
        return;
    }

    let Ok(name) = entry.file_name().into_string() else {
        return;
    };
    let Some(kind) = classify_managed_dir(&name) else {
        return;
    };

    cleanup_stale_run_dir(&path, kind, now);
}

fn cleanup_stale_run_dir(path: &Path, kind: ManagedDirKind, now: SystemTime) {
    if kind == ManagedDirKind::Staging {
        // A fresh staging dir may exist between creating `.lock` and acquiring
        // it; wait out the grace period before touching `.staging-*` at all.
        let modified = std::fs::metadata(path)
            .ok()
            .and_then(|meta| meta.modified().ok());
        if !is_older_than(modified, now, UNLOCKED_ORPHAN_GRACE_PERIOD) {
            return;
        }
    }

    let lock_path = path.join(LOCK_FILE_NAME);
    match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(lock_file) => match lock_file.try_lock() {
            Ok(()) => {
                remove_gc_roots_dir(path);
                drop(lock_file);
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => {
                log::warn!(
                    "failed to lock stale gc-roots dir {}: {error}",
                    path.display()
                );
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A missing lock file can mean a concurrent guard is mid-Drop or an
            // earlier crash/worker left a lockless dir behind. Reclaim it once
            // it outlives the short grace period.
            let modified = std::fs::metadata(path)
                .ok()
                .and_then(|meta| meta.modified().ok());
            if is_older_than(modified, now, UNLOCKED_ORPHAN_GRACE_PERIOD) {
                remove_gc_roots_dir(path);
            }
        }
        Err(error) => {
            log::warn!(
                "failed to inspect gc-roots lock {}: {error}",
                lock_path.display()
            );
        }
    }
}

fn is_legacy_nix_gc_root_symlink(path: &Path) -> bool {
    std::fs::read_link(path).is_ok_and(|target| target.starts_with("/nix/store"))
}

fn classify_managed_dir(name: &str) -> Option<ManagedDirKind> {
    let (kind, rest) = if let Some(rest) = name.strip_prefix(RUN_DIR_PREFIX) {
        (ManagedDirKind::Run, rest)
    } else {
        (
            ManagedDirKind::Staging,
            name.strip_prefix(STAGING_DIR_PREFIX)?,
        )
    };
    let (pid_str, uuid_hex) = rest.split_once('-')?;
    let pid: u32 = pid_str.parse().ok()?;
    let is_valid = pid > 0
        && uuid_hex.len() == 32
        && uuid_hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    is_valid.then_some(kind)
}

fn is_older_than(modified: Option<SystemTime>, now: SystemTime, max_age: Duration) -> bool {
    modified
        .and_then(|timestamp| now.duration_since(timestamp).ok())
        .is_some_and(|age| age >= max_age)
}

fn remove_stale_symlink(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            log::warn!(
                "failed to remove stale gc-root symlink {}: {error}",
                path.display()
            );
        }
    }
}

fn remove_gc_roots_dir(path: &Path) {
    if let Err(error) = std::fs::remove_dir_all(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            log::warn!("failed to remove gc-roots dir {}: {error}", path.display());
        }
    }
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
        assert_eq!(metadata.unknown_skips, Vec::<String>::new());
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

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "blzrd-test-{label}-{}-{}",
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn create_symlink(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn classify_managed_dir_requires_pid_and_hex_uuid() {
        let valid_uuid = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            classify_managed_dir(&format!("run-1234-{valid_uuid}")),
            Some(ManagedDirKind::Run)
        );
        assert_eq!(
            classify_managed_dir(&format!(".staging-1234-{valid_uuid}")),
            Some(ManagedDirKind::Staging)
        );

        assert_eq!(classify_managed_dir(&format!("run-0-{valid_uuid}")), None);
        assert_eq!(classify_managed_dir("run-424242-backup"), None);
        assert_eq!(classify_managed_dir("run-1234-"), None);
        assert_eq!(classify_managed_dir("run-1234"), None);
        assert_eq!(classify_managed_dir(&format!("run-abc-{valid_uuid}")), None);
        assert_eq!(
            classify_managed_dir(&format!("run--1234-{valid_uuid}")),
            None
        );
        assert_eq!(
            classify_managed_dir(&format!("other-1234-{valid_uuid}")),
            None
        );
        assert_eq!(
            classify_managed_dir("run-1234-0123456789ABCDEF0123456789ABCDEF"),
            None
        );
    }

    #[test]
    fn gc_roots_guard_removes_run_dir_and_symlinks_on_drop() {
        let root = TestTempDir::new("drop");
        let base_dir = root.path().join("blzrd");
        let target_file = root.path().join("store-entry.drv");
        std::fs::write(&target_file, b"drv").unwrap();

        let guard = prepare_gc_roots_dir(&base_dir).unwrap();
        let run_dir = guard.path().to_path_buf();
        assert!(run_dir.starts_with(&base_dir));
        assert!(run_dir.is_dir());

        create_symlink(&target_file, &run_dir.join("valid.drv"));
        create_symlink(
            Path::new("/nix/store/missing.drv"),
            &run_dir.join("dangling.drv"),
        );

        drop(guard);

        assert!(!run_dir.exists());
        assert!(base_dir.is_dir());
        assert!(target_file.exists());
    }

    #[test]
    fn prepare_gc_roots_rejects_symlink_base_dir() {
        let root = TestTempDir::new("symlink-base");
        let external_dir = root.path().join("external");
        std::fs::create_dir_all(&external_dir).unwrap();
        let preserved_link = external_dir.join("keep.drv");
        create_symlink(Path::new("/nix/store/keep.drv"), &preserved_link);

        let symlink_base = root.path().join("blzrd");
        create_symlink(&external_dir, &symlink_base);

        assert!(prepare_gc_roots_dir(&symlink_base).is_err());
        assert!(preserved_link.symlink_metadata().is_ok());
    }

    #[test]
    fn prepare_gc_roots_cleans_legacy_nix_symlinks_and_orphaned_run_dirs() {
        let root = TestTempDir::new("stale");
        let base_dir = root.path().join("blzrd");
        std::fs::create_dir_all(&base_dir).unwrap();

        let external_dir = root.path().join("external-dir");
        std::fs::create_dir_all(&external_dir).unwrap();
        std::fs::write(external_dir.join("sentinel"), b"keep").unwrap();

        let legacy_drv_link = base_dir.join("abc-nixos-system.drv");
        let legacy_darwin_link = base_dir.join("def-darwin-system.drv");
        let unrelated_symlink = base_dir.join("user-link");
        create_symlink(
            Path::new("/nix/store/abc-nixos-system.drv"),
            &legacy_drv_link,
        );
        create_symlink(
            Path::new("/nix/store/def-darwin-system.drv"),
            &legacy_darwin_link,
        );
        create_symlink(&external_dir, &unrelated_symlink);

        let orphaned_run = base_dir.join("run-424242-0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(&orphaned_run).unwrap();
        std::fs::write(orphaned_run.join(LOCK_FILE_NAME), b"").unwrap();
        create_symlink(
            Path::new("/nix/store/node.drv"),
            &orphaned_run.join("node.drv"),
        );

        let fresh_staging = base_dir.join(".staging-424242-abcdef0123456789abcdef0123456789");
        std::fs::create_dir_all(&fresh_staging).unwrap();
        std::fs::write(fresh_staging.join(LOCK_FILE_NAME), b"").unwrap();

        let lookalike_dir = base_dir.join("run-424242-backup");
        let unrelated_file = base_dir.join("notes.txt");
        let unrelated_dir = base_dir.join("other-dir");
        std::fs::create_dir_all(&lookalike_dir).unwrap();
        std::fs::write(&unrelated_file, b"keep").unwrap();
        std::fs::create_dir_all(&unrelated_dir).unwrap();

        let guard = prepare_gc_roots_dir(&base_dir).unwrap();

        assert!(legacy_drv_link.symlink_metadata().is_err());
        assert!(legacy_darwin_link.symlink_metadata().is_err());
        assert!(unrelated_symlink.symlink_metadata().is_ok());
        assert!(external_dir.join("sentinel").exists());
        assert!(!orphaned_run.exists());
        assert!(fresh_staging.is_dir());
        assert!(lookalike_dir.is_dir());
        assert!(unrelated_file.exists());
        assert!(unrelated_dir.is_dir());
        assert!(guard.path().is_dir());

        // An unlocked staging directory is reclaimed once it outlives the grace period.
        let staging_modified = std::fs::metadata(&fresh_staging)
            .unwrap()
            .modified()
            .unwrap();
        cleanup_stale_gc_roots(
            &base_dir,
            staging_modified + UNLOCKED_ORPHAN_GRACE_PERIOD - Duration::from_secs(1),
        );
        assert!(fresh_staging.is_dir());

        cleanup_stale_gc_roots(&base_dir, staging_modified + UNLOCKED_ORPHAN_GRACE_PERIOD);
        assert!(!fresh_staging.exists());
    }

    #[test]
    fn prepare_gc_roots_preserves_locked_concurrent_runs_even_when_old() {
        let root = TestTempDir::new("concurrent");
        let base_dir = root.path().join("blzrd");

        let guard_first = prepare_gc_roots_dir(&base_dir).unwrap();
        let first_link = guard_first.path().join("node-a.drv");
        create_symlink(Path::new("/nix/store/node-a.drv"), &first_link);

        let guard_second = prepare_gc_roots_dir(&base_dir).unwrap();
        assert_ne!(guard_first.path(), guard_second.path());
        assert!(guard_first.path().is_dir());
        assert!(first_link.symlink_metadata().is_ok());

        // Even 48 hours later, a run directory whose lock is held is never reclaimed.
        let modified = std::fs::metadata(guard_first.path())
            .unwrap()
            .modified()
            .unwrap();
        cleanup_stale_gc_roots(&base_dir, modified + Duration::from_hours(48));
        assert!(guard_first.path().is_dir());
        assert!(first_link.symlink_metadata().is_ok());
        assert!(guard_second.path().is_dir());

        let first_path = guard_first.path().to_path_buf();
        drop(guard_first);
        assert!(!first_path.exists());
        assert!(guard_second.path().is_dir());
    }

    #[test]
    fn cleanup_reclaims_lockless_orphan_only_after_grace_period() {
        let root = TestTempDir::new("lockless");
        let base_dir = root.path().join("blzrd");
        let lockless_run = base_dir.join("run-424242-fedcba9876543210fedcba9876543210");
        std::fs::create_dir_all(&lockless_run).unwrap();

        let modified = std::fs::metadata(&lockless_run)
            .unwrap()
            .modified()
            .unwrap();

        cleanup_stale_gc_roots(
            &base_dir,
            modified + UNLOCKED_ORPHAN_GRACE_PERIOD - Duration::from_secs(1),
        );
        assert!(lockless_run.is_dir());

        cleanup_stale_gc_roots(&base_dir, modified + UNLOCKED_ORPHAN_GRACE_PERIOD);
        assert!(!lockless_run.exists());
    }
}
