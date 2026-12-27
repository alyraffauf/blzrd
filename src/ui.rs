pub mod progress;
pub mod style;
pub mod terminal;

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fmt::{Display, Write as _};
use std::io::{self, IsTerminal};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use log::{Level, Log, Metadata, Record};
use tokio::task::JoinHandle;

use crate::cli::DEFAULT_PARALLEL;
use crate::models::{JobSpec, SystemType};
use crate::op::Operation;
use progress::LiveProgress;
use style::{format_duration, sanitize_text, ColorMode, Theme, SPINNER_FRAMES};
use terminal::{TerminalSize, TerminalSurface};

const SPINNER_INTERVAL: Duration = Duration::from_millis(80);
const LIVE_UPDATE_THROTTLE: Duration = Duration::from_millis(40);
const PHASE_BAR_WIDTH: usize = 24;
const JOB_BAR_WIDTH: usize = 8;

/// Column widths used to align job rows within a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnWidths {
    pub name: usize,
    pub system: usize,
    pub target: usize,
}

impl ColumnWidths {
    pub fn streaming_defaults() -> Self {
        Self {
            name: 14,
            system: 14,
            target: 0,
        }
    }

    pub fn from_jobs(jobs: &HashMap<String, JobSpec>) -> Self {
        let name = jobs
            .keys()
            .map(String::len)
            .max()
            .unwrap_or(14)
            .clamp(14, 28);
        let system = jobs
            .values()
            .map(|spec| spec.system.to_string().len())
            .max()
            .unwrap_or(5);
        let target = jobs
            .values()
            .map(|spec| spec.target().len())
            .max()
            .unwrap_or(0)
            .min(32);

        Self {
            name,
            system,
            target,
        }
    }
}

/// Configuration for a deployment phase section.
#[derive(Debug, Clone)]
pub struct SectionConfig {
    pub name: String,
    pub step_index: usize,
    pub step_total: usize,
    pub subtitle: Option<String>,
    pub total_jobs: Option<usize>,
    pub active_label: String,
    pub columns: ColumnWidths,
}

/// Metadata for a completed job line in permanent scrollback.
#[derive(Debug, Clone)]
pub struct JobRecord {
    pub name: String,
    pub system: SystemType,
    pub target: Option<String>,
    pub note: Option<String>,
    pub duration: Option<Duration>,
}

/// Run context rendered in the compact top banner.
#[derive(Debug, Clone, Copy)]
pub struct RunBanner<'a> {
    pub operation: Operation,
    pub flake: &'a str,
    pub build_host: &'a str,
    pub parallel: usize,
}

struct ActiveJob {
    name: String,
    target: Option<String>,
    started_at: Instant,
    progress: LiveProgress,
}

struct ActivePhase {
    config: SectionConfig,
    started_at: Instant,
    succeeded: usize,
    failed: usize,
    active_jobs: BTreeMap<String, ActiveJob>,
    last_render: Option<Instant>,
}

enum PhaseState {
    Idle,
    Active(ActivePhase),
}

struct UiState {
    surface: TerminalSurface,
    run_started: Instant,
    phase: PhaseState,
    spinner_tick: usize,
}

pub struct Ui {
    theme: Theme,
    state: Arc<Mutex<UiState>>,
    ticker: Mutex<Option<JoinHandle<()>>>,
}

impl Ui {
    pub fn new() -> Self {
        let is_tty = io::stderr().is_terminal();
        let is_dumb_term = env::var("TERM").is_ok_and(|term| term == "dumb");
        let is_interactive = is_tty && !is_dumb_term;
        let theme = Theme::new(ColorMode::detect(is_tty));

        Self {
            theme,
            state: Arc::new(Mutex::new(UiState {
                surface: TerminalSurface::new(is_interactive),
                run_started: Instant::now(),
                phase: PhaseState::Idle,
                spinner_tick: 0,
            })),
            ticker: Mutex::new(None),
        }
    }

    /// Install a `log` implementation backed by `env_logger` that coordinates stderr
    /// writes with the live terminal footer so debug logs never corrupt spinners.
    pub fn init_logger(&self) {
        let logger =
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                .build();
        let max_level = logger.filter();
        let bridge = UiLogger {
            logger,
            theme: self.theme,
            state: Arc::clone(&self.state),
        };
        if log::set_boxed_logger(Box::new(bridge)).is_ok() {
            log::set_max_level(max_level);
        }
    }

    /// Clear any active live footer before panic output prints to stderr so panic
    /// diagnostics are never overwritten by cursor-up cleanup.
    pub fn install_panic_hook(&self) {
        let state = Arc::clone(&self.state);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Ok(mut guard) = state.try_lock() {
                guard.phase = PhaseState::Idle;
                let mut stderr = io::stderr().lock();
                guard.surface.clear_footer(&mut stderr);
            }
            previous(info);
        }));
    }

    pub fn print_banner(&self, banner: RunBanner<'_>) {
        let flake = sanitize_text(banner.flake);
        let mut meta = vec![
            self.theme.bold(banner.operation),
            self.theme.dim("·"),
            flake,
        ];

        if banner.build_host != "localhost" {
            meta.push(self.theme.dim("·"));
            meta.push(
                self.theme
                    .dim(format!("build {}", sanitize_text(banner.build_host))),
            );
        }

        if banner.parallel != DEFAULT_PARALLEL {
            meta.push(self.theme.dim("·"));
            meta.push(self.theme.dim(format!("parallel {}", banner.parallel)));
        }

        let title = format!("{}  {}", self.theme.brand("◈ blzrd"), meta.join(" "));
        let mut state = self.lock_state();
        state.emit_permanent(self.theme, &[title, String::new()]);
    }

    pub fn print_blank_line(&self) {
        let mut state = self.lock_state();
        state.emit_permanent(self.theme, &[String::new()]);
    }

    pub fn print_warning(&self, message: impl Display) {
        // Format arbitrary Display values outside the mutex to prevent re-entrant log deadlocks.
        let rendered = sanitize_text(&message.to_string());
        let line = format!("  {} {rendered}", self.theme.warning("▲"));
        let mut state = self.lock_state();
        state.emit_permanent(self.theme, &[line]);
    }

    pub fn print_error(&self, error: &anyhow::Error) {
        let lines = format_error_block(self.theme, error);
        let mut state = self.lock_state();
        state.emit_permanent(self.theme, &lines);
    }

    pub fn start_section(&self, mut config: SectionConfig) {
        config.active_label = sanitize_text(&config.active_label);
        if let Some(subtitle) = &mut config.subtitle {
            *subtitle = sanitize_text(subtitle);
        }
        let header = format_section_header(self.theme, &config);

        let is_interactive = {
            let mut state = self.lock_state();
            assert!(
                matches!(state.phase, PhaseState::Idle),
                "a phase is already active"
            );

            state.phase = PhaseState::Active(ActivePhase {
                config,
                started_at: Instant::now(),
                succeeded: 0,
                failed: 0,
                active_jobs: BTreeMap::new(),
                last_render: None,
            });
            state.spinner_tick = 0;
            state.emit_permanent(self.theme, &[header]);
            state.surface.is_interactive()
        };

        if is_interactive {
            self.start_ticker();
        }
    }

    pub fn set_phase_activity(&self, activity: impl Into<String>) {
        let next_label = sanitize_text(&activity.into());
        let mut state = self.lock_state();
        let is_interactive = state.surface.is_interactive();
        let now = Instant::now();
        let should_render = {
            let phase = state.active_phase_mut();
            if phase.config.active_label == next_label {
                false
            } else {
                phase.config.active_label = next_label;
                let throttle_elapsed = phase
                    .last_render
                    .is_none_or(|last| now.duration_since(last) >= LIVE_UPDATE_THROTTLE);
                if is_interactive && throttle_elapsed {
                    phase.last_render = Some(now);
                    true
                } else {
                    false
                }
            }
        };

        if should_render {
            state.render_footer_now(self.theme, now);
        }
    }

    pub fn start_job(&self, name: &str, target: Option<String>, progress: LiveProgress) {
        let mut state = self.lock_state();
        let now = Instant::now();
        let phase = state.active_phase_mut();
        phase.active_jobs.insert(
            name.to_owned(),
            ActiveJob {
                name: sanitize_text(name),
                target: target.map(|value| sanitize_text(&value)),
                started_at: now,
                progress: sanitize_progress(progress),
            },
        );
        phase.last_render = Some(now);
        state.render_footer_now(self.theme, now);
    }

    pub fn update_job(&self, name: &str, progress: LiveProgress, non_tty_milestone: Option<&str>) {
        let progress = sanitize_progress(progress);
        let mut state = self.lock_state();
        let is_interactive = state.surface.is_interactive();
        let now = Instant::now();

        let should_render = {
            let phase = state.active_phase_mut();
            let Some(job) = phase.active_jobs.get_mut(name) else {
                return;
            };

            let kind_changed = progress_kind_changed(&job.progress, &progress);
            job.progress = progress;

            let throttle_elapsed = phase
                .last_render
                .is_none_or(|last| now.duration_since(last) >= LIVE_UPDATE_THROTTLE);
            if is_interactive && (kind_changed || throttle_elapsed) {
                phase.last_render = Some(now);
                true
            } else {
                false
            }
        };

        if should_render {
            state.render_footer_now(self.theme, now);
        } else if !is_interactive {
            if let Some(milestone) = non_tty_milestone {
                let columns = state.active_phase().config.columns;
                let line = format!(
                    "  {} {:<width$}  {}",
                    self.theme.dim("·"),
                    sanitize_text(name),
                    self.theme.dim(sanitize_text(milestone)),
                    width = columns.name,
                );
                state.emit_permanent(self.theme, &[line]);
            }
        }
    }

    pub fn finish_job_success(&self, record: &JobRecord) {
        let mut state = self.lock_state();
        let now = Instant::now();
        let (columns, duration) = {
            let phase = state.active_phase_mut();
            let elapsed = phase
                .active_jobs
                .remove(&record.name)
                .map(|job| now.duration_since(job.started_at));
            phase.succeeded += 1;
            phase.last_render = Some(now);
            (phase.config.columns, record.duration.or(elapsed))
        };

        let line = format_job_success(self.theme, record, columns, duration);
        state.emit_permanent(self.theme, &[line]);
    }

    pub fn finish_job_failure(&self, record: &JobRecord, error: impl Display) {
        // Format arbitrary Display error outside the mutex to prevent re-entrant log deadlocks.
        let error_text = error.to_string();
        let mut state = self.lock_state();
        let now = Instant::now();
        let (columns, duration) = {
            let phase = state.active_phase_mut();
            let elapsed = phase
                .active_jobs
                .remove(&record.name)
                .map(|job| now.duration_since(job.started_at));
            phase.failed += 1;
            phase.last_render = Some(now);
            (phase.config.columns, record.duration.or(elapsed))
        };

        let lines = format_job_failure(self.theme, record, columns, duration, &error_text);
        state.emit_permanent(self.theme, &lines);
    }

    pub fn finish_section_success(&self, verb: &str) {
        self.stop_ticker();
        let mut state = self.lock_state();
        let phase = state.take_active_phase();
        let elapsed = format_duration(phase.started_at.elapsed());
        let count_label = pluralize(phase.succeeded, "node", "nodes");
        let summary = format!(
            "  {} {}",
            self.theme.dim("─"),
            self.theme.dim(format!("{count_label} {verb} in {elapsed}"))
        );
        state.emit_permanent(self.theme, &[summary, String::new()]);
    }

    pub fn finish_section_failure(&self) {
        self.stop_ticker();
        let mut state = self.lock_state();
        let phase = state.take_active_phase();
        let elapsed = format_duration(phase.started_at.elapsed());
        let summary = format_section_failure_summary(
            self.theme,
            &phase.config.name,
            phase.succeeded,
            phase.failed,
            &elapsed,
        );
        state.emit_permanent(self.theme, &[summary, String::new()]);
    }

    pub fn finalize_success(&self, deployed_nodes: usize) {
        self.stop_ticker();
        let mut state = self.lock_state();
        assert!(
            matches!(state.phase, PhaseState::Idle),
            "a run cannot finish with an active phase"
        );

        let elapsed = format_duration(state.run_started.elapsed());
        let line = if deployed_nodes == 0 {
            format!(
                "{} {}  {}",
                self.theme.success("✓"),
                self.theme.success("Nothing to deploy"),
                self.theme.dim(elapsed),
            )
        } else {
            format!(
                "{} {}  {}",
                self.theme.success("✓"),
                self.theme.success("Deployment complete"),
                self.theme.dim(format!(
                    "{} · {elapsed}",
                    pluralize(deployed_nodes, "node", "nodes")
                )),
            )
        };
        state.emit_permanent(self.theme, &[line]);
    }

    pub fn finalize_failure(&self, succeeded: usize, failed: usize, total: usize) {
        self.stop_ticker();
        let mut state = self.lock_state();
        assert!(
            matches!(state.phase, PhaseState::Idle),
            "a run cannot finish with an active phase"
        );

        let elapsed = format_duration(state.run_started.elapsed());
        let line = if total > 0 {
            format!(
                "{} {}  {} · {} · {}",
                self.theme.failure("✗"),
                self.theme.failure("Deployment failed"),
                self.theme.dim(format!("{succeeded}/{total} succeeded")),
                self.theme.failure(format!("{failed} failed")),
                self.theme.dim(elapsed),
            )
        } else {
            format!(
                "{} {}  {}",
                self.theme.failure("✗"),
                self.theme.failure("Deployment failed"),
                self.theme.dim(elapsed),
            )
        };
        state.emit_permanent(self.theme, &[line]);
    }

    pub fn finalize_interrupted(&self) {
        self.stop_ticker();
        let mut state = self.lock_state();
        state.phase = PhaseState::Idle;
        let elapsed = format_duration(state.run_started.elapsed());
        let line = format!(
            "{} {}  {}",
            self.theme.warning("▲"),
            self.theme.warning("Interrupted"),
            self.theme.dim(elapsed),
        );
        state.emit_permanent(self.theme, &[String::new(), line]);
    }

    fn start_ticker(&self) {
        self.stop_ticker();
        let state = Arc::clone(&self.state);
        let theme = self.theme;
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(SPINNER_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;

            loop {
                interval.tick().await;
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                if matches!(guard.phase, PhaseState::Idle) {
                    break;
                }
                guard.spinner_tick = guard.spinner_tick.wrapping_add(1);
                let now = Instant::now();
                guard.render_footer_now(theme, now);
            }
        });

        *self.ticker.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
    }

    fn stop_ticker(&self) {
        if let Some(handle) = self
            .ticker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, UiState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Ui {
    fn drop(&mut self) {
        self.stop_ticker();
        let mut state = self.lock_state();
        // Mark phase idle under the same lock so an already-running ticker iteration or
        // globally retained logger cannot redraw the footer after cleanup.
        state.phase = PhaseState::Idle;
        let mut stderr = io::stderr().lock();
        state.surface.clear_footer(&mut stderr);
    }
}

impl UiState {
    fn active_phase(&self) -> &ActivePhase {
        match &self.phase {
            PhaseState::Active(phase) => phase,
            PhaseState::Idle => panic!("a job can only change in an active phase"),
        }
    }

    fn active_phase_mut(&mut self) -> &mut ActivePhase {
        match &mut self.phase {
            PhaseState::Active(phase) => phase,
            PhaseState::Idle => panic!("a job can only change in an active phase"),
        }
    }

    fn take_active_phase(&mut self) -> ActivePhase {
        match std::mem::replace(&mut self.phase, PhaseState::Idle) {
            PhaseState::Active(phase) => phase,
            PhaseState::Idle => panic!("a phase must be active when it finishes"),
        }
    }

    fn emit_permanent(&mut self, theme: Theme, permanent_lines: &[String]) {
        if !self.surface.is_interactive() {
            let mut stderr = io::stderr().lock();
            self.surface.write_permanent(
                &mut stderr,
                permanent_lines,
                &[],
                TerminalSize { cols: 80, rows: 24 },
            );
            return;
        }

        let size = TerminalSize::detect();
        let footer = self.build_footer(theme, Instant::now(), size);
        let mut stderr = io::stderr().lock();
        self.surface
            .write_permanent(&mut stderr, permanent_lines, &footer, size);
    }

    fn render_footer_now(&mut self, theme: Theme, now: Instant) {
        if !self.surface.is_interactive() {
            return;
        }

        let size = TerminalSize::detect();
        let footer = self.build_footer(theme, now, size);
        let mut stderr = io::stderr().lock();
        self.surface.render_footer(&mut stderr, &footer, size);
    }

    fn build_footer(&self, theme: Theme, now: Instant, size: TerminalSize) -> Vec<String> {
        if !size.supports_footer() {
            return Vec::new();
        }

        match &self.phase {
            PhaseState::Idle => Vec::new(),
            PhaseState::Active(phase) => {
                render_active_footer(phase, theme, self.spinner_tick, now, size)
            }
        }
    }
}

struct UiLogger {
    logger: env_logger::Logger,
    theme: Theme,
    state: Arc<Mutex<UiState>>,
}

impl Log for UiLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.logger.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        if !self.logger.matches(record) {
            return;
        }

        // Format before acquiring the mutex so a `Display` implementation that logs
        // recursively cannot deadlock on the non-reentrant std Mutex.
        let formatted = format_log_record(self.theme, record);
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.emit_permanent(self.theme, &formatted);
    }

    fn flush(&self) {}
}

fn format_log_record(theme: Theme, record: &Record<'_>) -> Vec<String> {
    let prefix = match record.level() {
        Level::Error => theme.failure("error"),
        Level::Warn => theme.warning("warn"),
        Level::Info => theme.accent("info"),
        Level::Debug => theme.dim("debug"),
        Level::Trace => theme.dim("trace"),
    };

    let body = record.args().to_string();
    let mut lines = Vec::new();
    for (index, raw_line) in body.lines().enumerate() {
        let clean = sanitize_text(raw_line);
        let text = if matches!(record.level(), Level::Debug | Level::Trace) {
            theme.dim(clean)
        } else {
            clean
        };
        if index == 0 {
            lines.push(format!("  [{prefix}] {text}"));
        } else {
            lines.push(format!("          {text}"));
        }
    }
    if lines.is_empty() {
        lines.push(format!("  [{prefix}]"));
    }
    lines
}

fn format_section_header(theme: Theme, config: &SectionConfig) -> String {
    let step = format!("{}/{}", config.step_index, config.step_total);
    let mut meta = step;
    if let Some(subtitle) = &config.subtitle {
        meta.push_str(" · ");
        meta.push_str(subtitle);
    }

    format!(
        "{} {}  {}",
        theme.phase("▸"),
        theme.phase(&config.name),
        theme.dim(meta),
    )
}

fn format_section_failure_summary(
    theme: Theme,
    phase_name: &str,
    succeeded: usize,
    failed: usize,
    elapsed: &str,
) -> String {
    if failed > 0 {
        let failed_text = theme.failure(format!("{failed} failed"));
        return format!(
            "  {} {}, {} {}",
            theme.dim("─"),
            theme.dim(format!("{succeeded} succeeded")),
            failed_text,
            theme.dim(format!("in {elapsed}")),
        );
    }

    if succeeded > 0 {
        return format!(
            "  {} {} {}",
            theme.failure("✗"),
            theme.failure(format!("{phase_name} failed after {elapsed}")),
            theme.dim(format!("({succeeded} succeeded)")),
        );
    }

    format!(
        "  {} {}",
        theme.failure("✗"),
        theme.failure(format!("{phase_name} failed after {elapsed}")),
    )
}

fn format_job_header(
    theme: Theme,
    marker: &str,
    record: &JobRecord,
    columns: ColumnWidths,
    duration: Option<Duration>,
) -> String {
    let name = sanitize_text(&record.name);
    let mut line = format!(
        "  {marker} {}  {}",
        theme.bold(format!("{name:<width$}", width = columns.name)),
        theme.system_badge(record.system, columns.system),
    );

    if let Some(target) = &record.target {
        let clean_target = sanitize_text(target);
        if columns.target > 0 {
            let _ = write!(
                line,
                "  {}",
                theme.dim(format!("{clean_target:<width$}", width = columns.target))
            );
        } else {
            let _ = write!(line, "  {}", theme.dim(clean_target));
        }
    }

    if let Some(duration) = duration {
        let _ = write!(
            line,
            "  {}",
            theme.dim(format!("{:>6}", format_duration(duration)))
        );
    }

    line
}

fn format_job_success(
    theme: Theme,
    record: &JobRecord,
    columns: ColumnWidths,
    duration: Option<Duration>,
) -> String {
    let mut line = format_job_header(theme, &theme.success("✓"), record, columns, duration);
    if let Some(note) = &record.note {
        let _ = write!(line, "  {}", theme.dim(sanitize_text(note)));
    }
    line
}

fn format_job_failure(
    theme: Theme,
    record: &JobRecord,
    columns: ColumnWidths,
    duration: Option<Duration>,
    error: &str,
) -> Vec<String> {
    let header = format_job_header(theme, &theme.failure("✗"), record, columns, duration);
    let mut lines = vec![header];
    for (index, error_line) in error.trim().lines().enumerate() {
        let connector = if index == 0 { "└" } else { " " };
        lines.push(format!(
            "    {} {}",
            theme.dim(connector),
            theme.error_detail(sanitize_text(error_line)),
        ));
    }
    lines
}

fn format_error_block(theme: Theme, error: &anyhow::Error) -> Vec<String> {
    let mut lines = Vec::new();
    let chain: Vec<_> = error.chain().collect();

    if let Some((first, causes)) = chain.split_first() {
        let first_text = first.to_string();
        for (index, line) in first_text.trim().lines().enumerate() {
            let clean = sanitize_text(line);
            if index == 0 {
                lines.push(format!(
                    "  {} {}",
                    theme.failure("✗"),
                    theme.error_detail(clean),
                ));
            } else {
                lines.push(format!("    {}", theme.error_detail(clean)));
            }
        }

        for cause in causes {
            let cause_text = cause.to_string();
            for (index, line) in cause_text.trim().lines().enumerate() {
                let clean = sanitize_text(line);
                if index == 0 {
                    lines.push(format!("    {} {}", theme.dim("└"), theme.dim(clean)));
                } else {
                    lines.push(format!("      {}", theme.dim(clean)));
                }
            }
        }
    }

    lines.push(String::new());
    lines
}

fn render_active_footer(
    phase: &ActivePhase,
    theme: Theme,
    spinner_tick: usize,
    now: Instant,
    size: TerminalSize,
) -> Vec<String> {
    let spinner = theme.spinner(SPINNER_FRAMES[spinner_tick % SPINNER_FRAMES.len()]);
    let phase_elapsed = format_duration(now.saturating_duration_since(phase.started_at));
    let completed = phase.succeeded + phase.failed;

    if phase.active_jobs.is_empty() {
        if let Some(total) = phase.config.total_jobs.filter(|&total| total > 0) {
            return vec![
                format!(
                    "  {spinner} {}  {}",
                    theme.accent(&phase.config.active_label),
                    theme.dim(&phase_elapsed),
                ),
                render_phase_bar(theme, completed, total, None, &phase_elapsed),
            ];
        }

        let line = if completed > 0 {
            format!(
                "  {spinner} {}  {}  {}",
                theme.accent(&phase.config.active_label),
                theme.dim(format!("{completed} found")),
                theme.dim(phase_elapsed),
            )
        } else {
            format!(
                "  {spinner} {}  {}",
                theme.accent(&phase.config.active_label),
                theme.dim(phase_elapsed),
            )
        };
        return vec![line];
    }

    let show_phase_bar = phase.config.total_jobs.is_some_and(|total| total > 0);
    let max_footer_rows = size.rows.saturating_sub(1);
    let max_job_rows = if show_phase_bar {
        max_footer_rows.saturating_sub(1)
    } else {
        max_footer_rows
    };

    let mut lines = Vec::new();
    let total_active = phase.active_jobs.len();
    let visible_count = if max_job_rows == 0 {
        0
    } else if total_active > max_job_rows {
        max_job_rows.saturating_sub(1)
    } else {
        total_active
    };

    let show_target = size.cols >= 76;
    for job in phase.active_jobs.values().take(visible_count) {
        lines.push(render_active_job_line(
            job,
            phase.config.columns,
            theme,
            &spinner,
            now,
            show_target,
        ));
    }

    if total_active > visible_count && max_job_rows > 0 {
        let hidden = total_active - visible_count;
        lines.push(format!(
            "  {}",
            theme.dim(format!("… +{hidden} more active"))
        ));
    }

    if let Some(total) = phase.config.total_jobs.filter(|&total| total > 0) {
        let active_opt = (total_active > 1).then_some(total_active);
        lines.push(render_phase_bar(
            theme,
            completed,
            total,
            active_opt,
            &phase_elapsed,
        ));
    }

    lines
}

fn render_phase_bar(
    theme: Theme,
    completed: usize,
    total: usize,
    active: Option<usize>,
    elapsed: &str,
) -> String {
    let done = completed as u64;
    let total_u64 = total as u64;
    let percent = (done.min(total_u64) * 100) / total_u64;
    let bar = theme.progress_bar(done, total_u64, PHASE_BAR_WIDTH);

    let mut stats = format!("{done}/{total} · {percent}%");
    if let Some(active_count) = active {
        let _ = write!(stats, " · {active_count} active");
    }
    let _ = write!(stats, " · {elapsed}");

    format!("  {bar}  {}", theme.dim(stats))
}

fn render_active_job_line(
    job: &ActiveJob,
    columns: ColumnWidths,
    theme: Theme,
    spinner: &str,
    now: Instant,
    show_target: bool,
) -> String {
    let elapsed = format_duration(now.saturating_duration_since(job.started_at));
    let mut line = format!(
        "  {spinner} {}",
        theme.bold(format!("{:<width$}", job.name, width = columns.name)),
    );

    if show_target {
        if let Some(target) = &job.target {
            let _ = write!(
                line,
                "  {}",
                theme.dim(format!("{:<width$}", target, width = columns.target))
            );
        }
    }

    match &job.progress {
        LiveProgress::Stage(stage) => {
            let _ = write!(line, "  {}", theme.accent(stage));
        }
        LiveProgress::Metered {
            label,
            completed,
            total,
            detail,
        } => {
            let bar = theme.progress_bar(*completed, *total, JOB_BAR_WIDTH);
            let _ = write!(
                line,
                "  {}  {bar}  {}",
                theme.accent(label),
                theme.dim(format!("{completed}/{total}")),
            );
            if let Some(detail) = detail {
                let _ = write!(line, "  {}", theme.dim(detail));
            }
        }
    }

    let _ = write!(line, "  {}", theme.dim(elapsed));
    line
}

fn sanitize_progress(progress: LiveProgress) -> LiveProgress {
    match progress {
        LiveProgress::Stage(stage) => LiveProgress::Stage(sanitize_text(&stage)),
        LiveProgress::Metered {
            label,
            completed,
            total,
            detail,
        } => LiveProgress::Metered {
            label: sanitize_text(&label),
            completed,
            total,
            detail: detail.map(|value| sanitize_text(&value)),
        },
    }
}

fn progress_kind_changed(left: &LiveProgress, right: &LiveProgress) -> bool {
    match (left, right) {
        (LiveProgress::Stage(_), LiveProgress::Stage(_)) => false,
        (
            LiveProgress::Metered {
                label: left_label, ..
            },
            LiveProgress::Metered {
                label: right_label, ..
            },
        ) => left_label != right_label,
        _ => true,
    }
}

fn pluralize(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_footer_caps_rows_to_terminal_height() {
        let now = Instant::now();
        let mut active_jobs = BTreeMap::new();
        for index in 0..8 {
            let name = format!("node-{index}");
            active_jobs.insert(
                name.clone(),
                ActiveJob {
                    name,
                    target: Some(format!("root@node-{index}")),
                    started_at: now,
                    progress: LiveProgress::Stage("copying closure".to_owned()),
                },
            );
        }

        let phase = ActivePhase {
            config: SectionConfig {
                name: "Deploying".to_owned(),
                step_index: 3,
                step_total: 3,
                subtitle: Some("switch".to_owned()),
                total_jobs: Some(8),
                active_label: "Deploying".to_owned(),
                columns: ColumnWidths {
                    name: 8,
                    system: 5,
                    target: 12,
                },
            },
            started_at: now,
            succeeded: 2,
            failed: 0,
            active_jobs,
            last_render: None,
        };

        let theme = Theme::new(ColorMode::Disabled);
        let lines = render_active_footer(&phase, theme, 0, now, TerminalSize { cols: 80, rows: 6 });

        assert_eq!(lines.len(), 5);
        assert!(lines[3].contains("+5 more active"));
        assert!(lines[4].contains("2/8"));
    }

    #[test]
    fn active_footer_renders_metered_copy_progress_and_phase_bar() {
        let now = Instant::now();
        let mut active_jobs = BTreeMap::new();
        active_jobs.insert(
            "evergrande".to_owned(),
            ActiveJob {
                name: "evergrande".to_owned(),
                target: Some("root@evergrande".to_owned()),
                started_at: now,
                progress: LiveProgress::Metered {
                    label: "copying".to_owned(),
                    completed: 48,
                    total: 142,
                    detail: Some("linux-6.12.9".to_owned()),
                },
            },
        );

        let phase = ActivePhase {
            config: SectionConfig {
                name: "Deploying".to_owned(),
                step_index: 3,
                step_total: 3,
                subtitle: Some("switch".to_owned()),
                total_jobs: Some(4),
                active_label: "Deploying".to_owned(),
                columns: ColumnWidths {
                    name: 10,
                    system: 5,
                    target: 15,
                },
            },
            started_at: now,
            succeeded: 1,
            failed: 0,
            active_jobs,
            last_render: None,
        };

        let theme = Theme::new(ColorMode::Disabled);
        let lines = render_active_footer(
            &phase,
            theme,
            2,
            now + Duration::from_millis(8300),
            TerminalSize {
                cols: 100,
                rows: 24,
            },
        );

        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("⠹ evergrande"));
        assert!(lines[0].contains("48/142"));
        assert!(lines[0].contains("linux-6.12.9"));
        assert!(lines[0].contains("8.3s"));
        assert!(lines[1].contains("1/4 · 25%"));
    }

    #[test]
    fn section_failure_summary_avoids_zero_failed_on_phase_errors() {
        let theme = Theme::new(ColorMode::Disabled);
        assert_eq!(
            format_section_failure_summary(theme, "Building", 3, 0, "4.2s"),
            "  ✗ Building failed after 4.2s (3 succeeded)"
        );
        assert_eq!(
            format_section_failure_summary(theme, "Evaluating", 0, 0, "1.1s"),
            "  ✗ Evaluating failed after 1.1s"
        );
        assert_eq!(
            format_section_failure_summary(theme, "Deploying", 2, 1, "9.0s"),
            "  ─ 2 succeeded, 1 failed in 9.0s"
        );
    }

    #[test]
    fn format_error_block_indents_cause_chain() {
        let error =
            anyhow::anyhow!("ssh connection refused").context("activation on root@mauville");
        let lines = format_error_block(Theme::new(ColorMode::Disabled), &error);

        assert_eq!(lines[0], "  ✗ activation on root@mauville");
        assert_eq!(lines[1], "    └ ssh connection refused");
        assert_eq!(lines[2], "");
    }
}
