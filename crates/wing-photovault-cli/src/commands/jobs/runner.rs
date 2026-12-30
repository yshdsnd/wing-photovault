//! Queue dispatcher (`wingpv jobs run`) integrating `wing_photovault_core::scheduler` with
//! `JobsDatabase` and spawned `wingpv --job-id <id>` worker processes.
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §3–§4.2.
//!
//! - Uses direct `Command::new(current_exe)` argument arrays (zero shell invocation).
//! - Validates persisted `args_json` (`QueuedJobArgs`, `schema_version = 1`) against an explicit
//!   subcommand allowlist and forbidden-option blocklist before spawning.
//! - Never preempts jobs whose persisted `args_json` cannot be safely re-dispatched (e.g. normal
//!   foreground invocations).
//! - Uses conditional CAS transitions (`block_queued_job_if_unchanged` /
//!   `block_preempted_job_if_unchanged`) so stale snapshots never overwrite live workers or
//!   `Paused(User)` jobs.
//! - Handles pre-adoption child exits uniformly in both `--once` and drain modes, with backoff
//!   for transient failures and blocking on permanent argument errors.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::warn;
use wing_photovault_core::config::Config;
use wing_photovault_core::safety_lock::SafetyLockDir;
use wing_photovault_core::scheduler::{
    evaluate_schedule, expand_resources_with_io_groups, is_op_preemptible, ScheduledJobView,
    SchedulerConfig, SchedulerPriority, SchedulerResource, SchedulerResourceKind,
};
use wing_photovault_db::{
    ControlRequest, JobPriority, JobRecord, JobResourceSpec, JobState, JobsDatabase, PauseReason,
    ResourceKind, SchedulableJob,
};

use crate::cli::OutputFormat;
use crate::common::print_json;

use super::{canonical_catalog_path_string, verify_job_scope_and_catalog};

pub(crate) const QUEUED_JOB_ARGS_SCHEMA_VERSION: u32 = 1;

const ALLOWED_WORKER_SUBCOMMANDS: &[&str] = &["scan", "verify", "backup", "move", "import"];

const FORBIDDEN_WORKER_FLAGS: &[&str] = &[
    "--job-id",
    "--config",
    "-c",
    "--dry-run",
    "-n",
    "--background",
    "-b",
    "--foreground",
    "-f",
    "--help",
    "-h",
    "--help-expert",
];

const MAX_PRE_ADOPTION_RETRIES: u32 = 3;

/// Versioned argument envelope stored in `jobs.args_json` for queued worker dispatch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct QueuedJobArgs {
    pub(crate) schema_version: u32,
    pub(crate) argv: Vec<String>,
}

impl QueuedJobArgs {
    /// Parse and strictly validate `args_json` against the worker subcommand allowlist and
    /// forbidden-flag blocklist.
    pub(crate) fn parse_and_validate(raw: &str, expected_op_type: &str) -> Result<Self> {
        let parsed: Self = serde_json::from_str(raw)
            .with_context(|| "invalid args_json: expected QueuedJobArgs object")?;
        if parsed.schema_version != QUEUED_JOB_ARGS_SCHEMA_VERSION {
            anyhow::bail!(
                "unsupported QueuedJobArgs schema_version={} (expected {})",
                parsed.schema_version,
                QUEUED_JOB_ARGS_SCHEMA_VERSION
            );
        }
        let Some(subcmd) = parsed.argv.first() else {
            anyhow::bail!("QueuedJobArgs.argv must not be empty");
        };
        if !ALLOWED_WORKER_SUBCOMMANDS.contains(&subcmd.as_str()) {
            anyhow::bail!("subcommand '{subcmd}' is not allowed for queued worker dispatch");
        }
        if subcmd != expected_op_type {
            anyhow::bail!(
                "QueuedJobArgs subcommand '{subcmd}' does not match job op_type '{expected_op_type}'"
            );
        }
        for tok in &parsed.argv {
            if tok.is_empty() || tok.contains('\0') {
                anyhow::bail!("QueuedJobArgs.argv contains an empty or NUL token");
            }
            for forbidden in FORBIDDEN_WORKER_FLAGS {
                if tok == forbidden
                    || tok
                        .strip_prefix(forbidden)
                        .is_some_and(|rest| rest.starts_with('='))
                {
                    anyhow::bail!(
                        "forbidden flag '{tok}' is not allowed in QueuedJobArgs.argv"
                    );
                }
            }
        }
        Ok(parsed)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct JobRunReport {
    pub(crate) once: bool,
    pub(crate) ticks: u64,
    pub(crate) dispatched: u64,
    pub(crate) preempted: u64,
    pub(crate) requeued: u64,
    pub(crate) blocked: u64,
    pub(crate) elapsed_ms: u128,
    pub(crate) dispatched_job_ids: Vec<String>,
    pub(crate) preempted_job_ids: Vec<String>,
    pub(crate) requeued_job_ids: Vec<String>,
    pub(crate) blocked_job_ids: Vec<String>,
}

impl JobRunReport {
    /// Release per-tick job ID lists while keeping cumulative counters intact (O(1) memory for
    /// long-running daemon mode).
    pub(crate) fn clear_job_ids(&mut self) {
        self.dispatched_job_ids.clear();
        self.preempted_job_ids.clear();
        self.requeued_job_ids.clear();
        self.blocked_job_ids.clear();
    }
}

fn is_stopping(stop_flag: Option<&AtomicBool>) -> bool {
    stop_flag.is_some_and(|flag| flag.load(Ordering::Acquire))
}

fn to_scheduler_view(cfg: &Config, job: &JobRecord) -> ScheduledJobView {
    let base_resources: Vec<SchedulerResource> = job
        .resources
        .iter()
        .map(to_scheduler_resource)
        .collect();
    let resources = expand_resources_with_io_groups(cfg, &base_resources);
    let priority = match job.priority {
        JobPriority::Low => SchedulerPriority::Low,
        JobPriority::Normal => SchedulerPriority::Normal,
        JobPriority::High => SchedulerPriority::High,
    };
    // Only preempt active jobs whose persisted args_json can actually be re-dispatched as a
    // QueuedJobArgs worker. Ordinary foreground jobs use operation-specific metadata JSON and
    // must never be preempted into an unresumable Paused(Preempted) state.
    let preemptible = is_op_preemptible(&job.op_type)
        && QueuedJobArgs::parse_and_validate(&job.args_json, &job.op_type).is_ok();
    ScheduledJobView {
        job_id: job.job_id.clone(),
        op_type: job.op_type.clone(),
        priority,
        preemptible,
        created_at: job.created_at,
        resources,
        is_draining: matches!(job.state, JobState::Pausing | JobState::Cancelling),
    }
}

fn to_scheduler_resource(spec: &JobResourceSpec) -> SchedulerResource {
    let kind = match spec.kind {
        ResourceKind::Catalog => SchedulerResourceKind::Catalog,
        ResourceKind::Storage => SchedulerResourceKind::Storage,
        ResourceKind::IoGroup => SchedulerResourceKind::IoGroup,
    };
    SchedulerResource {
        kind,
        id: spec.id.clone(),
        mode: spec.mode,
    }
}

fn render_job_run_report(report: &JobRunReport, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => print_json(report)?,
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(report)?),
        OutputFormat::Text => {
            println!(
                "ticks={} dispatched={} preempted={} requeued={} blocked={} elapsed={}ms",
                report.ticks,
                report.dispatched,
                report.preempted,
                report.requeued,
                report.blocked,
                report.elapsed_ms
            );
        }
    }
    Ok(())
}

fn record_blocked(report: &mut JobRunReport, job_id: &str) {
    report.blocked += 1;
    report.blocked_job_ids.push(job_id.to_string());
}

fn verify_worker_declared_resources(job: &JobRecord) -> Result<()> {
    if !job.resources.iter().any(|r| r.kind == ResourceKind::Storage) {
        anyhow::bail!(
            "queued job '{}' (op_type='{}') must declare at least one storage resource",
            job.job_id,
            job.op_type
        );
    }
    Ok(())
}

fn handle_finished_child(
    jid: &str,
    expected_attempt_no: i64,
    exit_code: Option<i32>,
    jobs_db: &JobsDatabase,
    report: &mut JobRunReport,
    backoff: &mut HashMap<String, (u32, Instant)>,
) {
    // Exit code 2 indicates clap rejected the worker arguments before JobSession could adopt.
    if exit_code == Some(2) {
        match jobs_db.block_queued_job_if_unchanged(
            jid,
            expected_attempt_no,
            "worker exited with invalid arguments (exit code 2)",
            Some("INVALID_ARGS"),
        ) {
            Ok(true) => {
                backoff.remove(jid);
                record_blocked(report, jid);
            }
            Ok(false) => {
                backoff.remove(jid);
            }
            Err(err) => {
                warn!(job_id = %jid, error = %err, "failed to block invalid-arg queued job");
            }
        }
        return;
    }

    let still_same_queued = jobs_db
        .get_job(jid)
        .ok()
        .flatten()
        .is_some_and(|j| j.state == JobState::Queued)
        && jobs_db
            .latest_attempt_no(jid)
            .is_ok_and(|n| n == expected_attempt_no);

    if still_same_queued {
        if exit_code == Some(0) {
            match jobs_db.block_queued_job_if_unchanged(
                jid,
                expected_attempt_no,
                "worker exited cleanly without adopting job",
                Some("WORKER_DID_NOT_ADOPT"),
            ) {
                Ok(true) => record_blocked(report, jid),
                Ok(false) => {}
                Err(err) => {
                    warn!(job_id = %jid, error = %err, "failed to block unadopted exit-0 queued job");
                }
            }
            backoff.remove(jid);
            return;
        }

        let retries = backoff.get(jid).map(|(c, _)| *c + 1).unwrap_or(1);
        if retries >= MAX_PRE_ADOPTION_RETRIES {
            if let Ok(true) = jobs_db.block_queued_job_if_unchanged(
                jid,
                expected_attempt_no,
                "worker failed repeatedly before adopting job",
                Some("WORKER_START_FAILED"),
            ) {
                record_blocked(report, jid);
            }
            backoff.remove(jid);
        } else {
            let delay = Duration::from_millis(500 * u64::from(retries));
            backoff.insert(jid.to_string(), (retries, Instant::now() + delay));
        }
        return;
    }

    backoff.remove(jid);
}

fn reap_finished_children(
    in_flight: &mut HashMap<String, (Child, i64)>,
    jobs_db: &JobsDatabase,
    report: &mut JobRunReport,
    backoff: &mut HashMap<String, (u32, Instant)>,
) {
    let mut done_ids: Vec<(String, i64, Option<i32>)> = Vec::new();
    for (jid, (child, attempt_no)) in in_flight.iter_mut() {
        match child.try_wait() {
            Ok(Some(status)) => {
                done_ids.push((jid.clone(), *attempt_no, status.code()));
            }
            Ok(None) => {}
            Err(err) => {
                warn!(job_id = %jid, error = %err, "failed to poll worker child process");
                done_ids.push((jid.clone(), *attempt_no, None));
            }
        }
    }
    for (jid, attempt_no, code) in done_ids {
        in_flight.remove(&jid);
        handle_finished_child(&jid, attempt_no, code, jobs_db, report, backoff);
    }
}

/// Per-tick scheduling summary returned by [`JobDispatcher::tick`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TickSummary {
    pub(crate) active_count: usize,
    pub(crate) queued_count: usize,
    pub(crate) preempted_count: usize,
    pub(crate) has_backed_off_queued: bool,
    pub(crate) requeued_this_tick: u64,
    pub(crate) dispatched_this_tick: u64,
}

impl TickSummary {
    pub(crate) fn is_idle(&self, in_flight: usize) -> bool {
        in_flight == 0
            && self.active_count == 0
            && self.queued_count == 0
            && self.preempted_count == 0
            && !self.has_backed_off_queued
            && self.requeued_this_tick == 0
            && self.dispatched_this_tick == 0
    }
}

/// Reusable queue dispatcher shared by `wingpv jobs run` and `wingpv daemon run`.
pub(crate) struct JobDispatcher<'a> {
    config_path: &'a Path,
    cfg: &'a Config,
    jobs_db: JobsDatabase,
    catalog_path: String,
    lock_dir: SafetyLockDir,
    exe_path: std::path::PathBuf,
    scheduler_cfg: SchedulerConfig,
    in_flight: HashMap<String, (Child, i64)>,
    backoff: HashMap<String, (u32, Instant)>,
}

impl<'a> JobDispatcher<'a> {
    pub(crate) fn new(
        config_path: &'a Path,
        cfg: &'a Config,
        jobs_db: JobsDatabase,
    ) -> Result<Self> {
        let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
        let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)?;
        let exe_path =
            std::env::current_exe().context("failed to resolve current wingpv executable path")?;
        let scheduler_cfg = SchedulerConfig {
            max_concurrent_jobs: cfg.jobs.max_concurrent_jobs,
            max_queued_jobs: cfg.jobs.max_queued_jobs,
        };
        Ok(Self {
            config_path,
            cfg,
            jobs_db,
            catalog_path,
            lock_dir,
            exe_path,
            scheduler_cfg,
            in_flight: HashMap::new(),
            backoff: HashMap::new(),
        })
    }

    pub(crate) fn jobs_db(&self) -> &JobsDatabase {
        &self.jobs_db
    }

    pub(crate) fn catalog_path(&self) -> &str {
        &self.catalog_path
    }

    pub(crate) fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub(crate) fn tick(&mut self, report: &mut JobRunReport) -> Result<TickSummary> {
        self.tick_with_stop(report, None)
    }

    /// Execute one scheduling tick. When `stop_flag` is set (either before the tick or while
    /// iterating), still reaps finished children and evaluates current counts, but immediately
    /// skips all new requeues, preemptions, and worker spawns.
    pub(crate) fn tick_with_stop(
        &mut self,
        report: &mut JobRunReport,
        stop_flag: Option<&AtomicBool>,
    ) -> Result<TickSummary> {
        report.ticks += 1;
        reap_finished_children(
            &mut self.in_flight,
            &self.jobs_db,
            report,
            &mut self.backoff,
        );

        if let Err(err) = self.jobs_db.detect_interrupted_jobs(
            &self.catalog_path,
            &self.cfg.host.id,
            &self.lock_dir,
        ) {
            warn!(error = %err, "failed to detect interrupted jobs during dispatch tick");
        }

        let schedulable: Vec<SchedulableJob> = self
            .jobs_db
            .list_schedulable_jobs(&self.catalog_path, &self.cfg.host.id)?;
        let job_map: HashMap<&str, (&JobRecord, i64)> = schedulable
            .iter()
            .map(|entry| {
                (
                    entry.job.job_id.as_str(),
                    (&entry.job, entry.latest_attempt_no),
                )
            })
            .collect();

        let now = Instant::now();
        let mut active_views = Vec::new();
        let mut queued_views = Vec::new();
        let mut paused_preempted_views = Vec::new();
        let mut has_backed_off_queued = false;

        for entry in &schedulable {
            let job = &entry.job;
            let expected_no = entry.latest_attempt_no;
            let view = to_scheduler_view(self.cfg, job);
            if job.state.is_live_worker_state() || self.in_flight.contains_key(&job.job_id) {
                active_views.push(view);
            } else if job.state == JobState::Queued {
                if self
                    .backoff
                    .get(&job.job_id)
                    .is_some_and(|(_, next_try)| now < *next_try)
                {
                    has_backed_off_queued = true;
                    continue;
                }
                queued_views.push(view);
            } else if job.state == JobState::Paused
                && job.pause_reason == Some(PauseReason::Preempted)
            {
                // Pre-filter unresumable Paused(Preempted) jobs BEFORE evaluate_schedule so they
                // transition to Blocked instead of reserving resources forever.
                if let Err(err) = verify_worker_declared_resources(job) {
                    let msg = format!("pre-requeue check failed: {err}");
                    match self.jobs_db.block_preempted_job_if_unchanged(
                        &job.job_id,
                        expected_no,
                        &msg,
                        Some("INVALID_RESOURCES"),
                    ) {
                        Ok(true) => record_blocked(report, &job.job_id),
                        Ok(false) => {}
                        Err(db_err) => {
                            warn!(
                                job_id = %job.job_id,
                                error = %db_err,
                                "failed to block preempted job with invalid resources"
                            );
                        }
                    }
                    continue;
                }
                let precheck = QueuedJobArgs::parse_and_validate(&job.args_json, &job.op_type)
                    .and_then(|_| verify_job_scope_and_catalog(self.cfg, job, true));
                if let Err(err) = precheck {
                    let msg = format!("pre-requeue check failed: {err}");
                    match self.jobs_db.block_preempted_job_if_unchanged(
                        &job.job_id,
                        expected_no,
                        &msg,
                        Some("PRECHECK_FAILED"),
                    ) {
                        Ok(true) => record_blocked(report, &job.job_id),
                        Ok(false) => {}
                        Err(db_err) => {
                            warn!(
                                job_id = %job.job_id,
                                error = %db_err,
                                "failed to block unresumable preempted job"
                            );
                        }
                    }
                    continue;
                }
                paused_preempted_views.push(view);
            }
        }

        if is_stopping(stop_flag) {
            return Ok(TickSummary {
                active_count: active_views.len(),
                queued_count: queued_views.len(),
                preempted_count: paused_preempted_views.len(),
                has_backed_off_queued,
                requeued_this_tick: 0,
                dispatched_this_tick: 0,
            });
        }

        let decision = evaluate_schedule(
            &self.scheduler_cfg,
            &active_views,
            &queued_views,
            &paused_preempted_views,
        );

        let mut requeued_this_tick = 0u64;
        for jid in &decision.requeue_preempted_job_ids {
            if is_stopping(stop_flag) {
                break;
            }
            match self
                .jobs_db
                .requeue_preempted_job(jid, self.cfg.jobs.max_queued_jobs)
            {
                Ok(true) => {
                    requeued_this_tick += 1;
                    report.requeued += 1;
                    report.requeued_job_ids.push(jid.clone());
                }
                Ok(false) => {}
                Err(err) => {
                    warn!(job_id = %jid, error = %err, "failed to auto-requeue preempted job");
                }
            }
        }

        for jid in &decision.preempt_job_ids {
            if is_stopping(stop_flag) {
                break;
            }
            match self.jobs_db.request_control(
                jid,
                ControlRequest::Pause,
                Some(PauseReason::Preempted),
            ) {
                Ok(_) => {
                    report.preempted += 1;
                    report.preempted_job_ids.push(jid.clone());
                }
                Err(err) => {
                    warn!(job_id = %jid, error = %err, "failed to request preemption pause");
                }
            }
        }

        let mut dispatched_this_tick = 0u64;
        for jid in &decision.dispatch_job_ids {
            if is_stopping(stop_flag) {
                break;
            }
            let Some(&(job, expected_no)) = job_map.get(jid.as_str()) else {
                continue;
            };
            let parsed_args = match QueuedJobArgs::parse_and_validate(&job.args_json, &job.op_type)
            {
                Ok(args) => args,
                Err(err) => {
                    let msg = format!("invalid queued job arguments: {err}");
                    if let Ok(true) = self.jobs_db.block_queued_job_if_unchanged(
                        jid,
                        expected_no,
                        &msg,
                        Some("INVALID_ARGS"),
                    ) {
                        self.backoff.remove(jid);
                        record_blocked(report, jid);
                    }
                    continue;
                }
            };
            if let Err(err) = verify_worker_declared_resources(job) {
                let msg = format!("dispatch pre-check failed: {err}");
                if let Ok(true) = self.jobs_db.block_queued_job_if_unchanged(
                    jid,
                    expected_no,
                    &msg,
                    Some("INVALID_RESOURCES"),
                ) {
                    self.backoff.remove(jid);
                    record_blocked(report, jid);
                }
                continue;
            }
            if let Err(err) = verify_job_scope_and_catalog(self.cfg, job, true) {
                let msg = format!("dispatch pre-check failed: {err}");
                if let Ok(true) = self.jobs_db.block_queued_job_if_unchanged(
                    jid,
                    expected_no,
                    &msg,
                    Some("PRECHECK_FAILED"),
                ) {
                    self.backoff.remove(jid);
                    record_blocked(report, jid);
                }
                continue;
            }

            if is_stopping(stop_flag) {
                break;
            }

            let mut cmd = Command::new(&self.exe_path);
            cmd.arg("--config")
                .arg(self.config_path)
                .arg("--job-id")
                .arg(jid)
                .arg("--no-pager")
                .arg("--no-color")
                .arg("--quiet")
                .args(&parsed_args.argv)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            match cmd.spawn() {
                Ok(child) => {
                    self.in_flight.insert(jid.clone(), (child, expected_no));
                    dispatched_this_tick += 1;
                    report.dispatched += 1;
                    report.dispatched_job_ids.push(jid.clone());
                }
                Err(err) => {
                    let msg = format!("failed to spawn worker process: {err}");
                    if let Ok(true) = self.jobs_db.block_queued_job_if_unchanged(
                        jid,
                        expected_no,
                        &msg,
                        Some("SPAWN_FAILED"),
                    ) {
                        self.backoff.remove(jid);
                        record_blocked(report, jid);
                    }
                    warn!(job_id = %jid, error = %err, "failed to spawn worker process");
                }
            }
        }

        Ok(TickSummary {
            active_count: active_views.len(),
            queued_count: queued_views.len(),
            preempted_count: paused_preempted_views.len(),
            has_backed_off_queued,
            requeued_this_tick,
            dispatched_this_tick,
        })
    }

    pub(crate) fn wait_all_in_flight(&mut self, report: &mut JobRunReport) {
        for (jid, (mut child, attempt_no)) in self.in_flight.drain() {
            match child.wait() {
                Ok(status) => {
                    handle_finished_child(
                        &jid,
                        attempt_no,
                        status.code(),
                        &self.jobs_db,
                        report,
                        &mut self.backoff,
                    );
                }
                Err(err) => {
                    warn!(job_id = %jid, error = %err, "failed waiting for spawned worker");
                    handle_finished_child(
                        &jid,
                        attempt_no,
                        None,
                        &self.jobs_db,
                        report,
                        &mut self.backoff,
                    );
                }
            }
        }
    }
}

pub(crate) fn cmd_jobs_run(
    config_path: &Path,
    cfg: &Config,
    jobs_db_path: &Path,
    once: bool,
    interval_ms: u64,
    format: OutputFormat,
) -> Result<()> {
    if !(50..=5000).contains(&interval_ms) {
        anyhow::bail!("--interval-ms must be between 50 and 5000");
    }

    let started = Instant::now();
    let mut report = JobRunReport {
        once,
        ..Default::default()
    };

    if !jobs_db_path.exists() {
        report.elapsed_ms = started.elapsed().as_millis();
        return render_job_run_report(&report, format);
    }

    let jobs_db = JobsDatabase::open_existing(jobs_db_path).with_context(|| {
        format!(
            "failed to open job ledger database '{}'",
            jobs_db_path.display()
        )
    })?;
    let mut dispatcher = JobDispatcher::new(config_path, cfg, jobs_db)?;

    loop {
        let summary = dispatcher.tick(&mut report)?;

        if once {
            dispatcher.wait_all_in_flight(&mut report);
            break;
        }

        // In drain mode (`jobs run` without `--once`), do not hang forever on an un-requeueable
        // Paused(Preempted) job when nothing is running, queued, or requeued.
        if dispatcher.in_flight_count() == 0
            && summary.active_count == 0
            && summary.queued_count == 0
            && !summary.has_backed_off_queued
            && summary.requeued_this_tick == 0
            && summary.dispatched_this_tick == 0
        {
            break;
        }

        thread::sleep(Duration::from_millis(interval_ms));
    }

    report.elapsed_ms = started.elapsed().as_millis();
    render_job_run_report(&report, format)
}

#[cfg(test)]
mod tests;
