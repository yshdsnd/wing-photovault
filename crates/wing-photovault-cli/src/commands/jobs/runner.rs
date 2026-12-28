//! Queue dispatcher (`wingpv jobs run`) integrating `wing_photovault_core::scheduler` with
//! `JobsDatabase` and spawned `wingpv --job-id <id>` worker processes.
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §3–§4.2.
//!
//! - Uses direct `Command::new(current_exe)` argument arrays (zero shell invocation).
//! - Validates persisted `args_json` (`QueuedJobArgs`, `schema_version = 1`) against an explicit
//!   subcommand allowlist and forbidden-option blocklist before spawning.
//! - Re-validates catalog identity, pending journals, and declared storage health/volume/mount
//!   via `verify_job_scope_and_catalog` before dispatching or auto-requeueing.
//! - Workers remain solely responsible for Safety Lock enforcement and data integrity.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Child, Command, Stdio};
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
    ResourceKind,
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
    "--help",
    "-h",
    "--help-expert",
];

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
    ScheduledJobView {
        job_id: job.job_id.clone(),
        op_type: job.op_type.clone(),
        priority,
        preemptible: is_op_preemptible(&job.op_type),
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

fn reap_finished_children(
    in_flight: &mut HashMap<String, Child>,
    jobs_db: &JobsDatabase,
) {
    let mut done_ids: Vec<(String, Option<i32>)> = Vec::new();
    for (jid, child) in in_flight.iter_mut() {
        match child.try_wait() {
            Ok(Some(status)) => {
                done_ids.push((jid.clone(), status.code()));
            }
            Ok(None) => {}
            Err(err) => {
                warn!(job_id = %jid, error = %err, "failed to poll worker child process");
                done_ids.push((jid.clone(), None));
            }
        }
    }
    for (jid, code) in done_ids {
        in_flight.remove(&jid);
        // If clap rejected the worker arguments (exit code 2) before JobSession started,
        // transition Queued -> Failed so the dispatcher does not spin-loop.
        if code == Some(2) {
            if let Ok(Some(job)) = jobs_db.get_job(&jid) {
                if job.state == JobState::Queued {
                    let _ = jobs_db.transition_state(
                        &jid,
                        JobState::Failed,
                        None,
                        Some("worker exited with invalid arguments (exit code 2)"),
                        Some("INVALID_ARGS"),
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
    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)?;
    let exe_path =
        std::env::current_exe().context("failed to resolve current wingpv executable path")?;
    let scheduler_cfg = SchedulerConfig {
        max_concurrent_jobs: cfg.jobs.max_concurrent_jobs,
        max_queued_jobs: cfg.jobs.max_queued_jobs,
    };

    let mut in_flight: HashMap<String, Child> = HashMap::new();

    loop {
        report.ticks += 1;
        reap_finished_children(&mut in_flight, &jobs_db);

        if let Err(err) = jobs_db.detect_interrupted_jobs(&catalog_path, &cfg.host.id, &lock_dir) {
            warn!(error = %err, "failed to detect interrupted jobs during dispatch tick");
        }

        let schedulable = jobs_db.list_schedulable_jobs(&catalog_path, &cfg.host.id)?;
        let job_map: HashMap<&str, &JobRecord> = schedulable
            .iter()
            .map(|j| (j.job_id.as_str(), j))
            .collect();

        let mut active_views = Vec::new();
        let mut queued_views = Vec::new();
        let mut paused_preempted_views = Vec::new();

        for job in &schedulable {
            let view = to_scheduler_view(cfg, job);
            if job.state.is_live_worker_state() || in_flight.contains_key(&job.job_id) {
                active_views.push(view);
            } else if job.state == JobState::Queued {
                queued_views.push(view);
            } else if job.state == JobState::Paused
                && job.pause_reason == Some(PauseReason::Preempted)
            {
                paused_preempted_views.push(view);
            }
        }

        let decision = evaluate_schedule(
            &scheduler_cfg,
            &active_views,
            &queued_views,
            &paused_preempted_views,
        );

        let mut requeued_this_tick = 0u64;
        for jid in &decision.requeue_preempted_job_ids {
            let Some(job) = job_map.get(jid.as_str()) else {
                continue;
            };
            if let Err(err) = verify_job_scope_and_catalog(cfg, job, true) {
                warn!(
                    job_id = %jid,
                    error = %err,
                    "skipping auto-requeue of preempted job because pre-check failed"
                );
                continue;
            }
            match jobs_db.requeue_preempted_job(jid, cfg.jobs.max_queued_jobs) {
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
            match jobs_db.request_control(jid, ControlRequest::Pause, Some(PauseReason::Preempted))
            {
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
            let Some(job) = job_map.get(jid.as_str()) else {
                continue;
            };
            let parsed_args = match QueuedJobArgs::parse_and_validate(&job.args_json, &job.op_type)
            {
                Ok(args) => args,
                Err(err) => {
                    let msg = format!("invalid queued job arguments: {err}");
                    let _ = jobs_db.transition_state(
                        jid,
                        JobState::Blocked,
                        None,
                        Some(&msg),
                        Some("INVALID_ARGS"),
                    );
                    report.blocked += 1;
                    report.blocked_job_ids.push(jid.clone());
                    continue;
                }
            };
            if let Err(err) = verify_job_scope_and_catalog(cfg, job, true) {
                let msg = format!("dispatch pre-check failed: {err}");
                let _ = jobs_db.transition_state(
                    jid,
                    JobState::Blocked,
                    None,
                    Some(&msg),
                    Some("PRECHECK_FAILED"),
                );
                report.blocked += 1;
                report.blocked_job_ids.push(jid.clone());
                continue;
            }

            let mut cmd = Command::new(&exe_path);
            cmd.arg("--config")
                .arg(config_path)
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
                    in_flight.insert(jid.clone(), child);
                    dispatched_this_tick += 1;
                    report.dispatched += 1;
                    report.dispatched_job_ids.push(jid.clone());
                }
                Err(err) => {
                    let msg = format!("failed to spawn worker process: {err}");
                    let _ = jobs_db.transition_state(
                        jid,
                        JobState::Failed,
                        None,
                        Some(&msg),
                        Some("SPAWN_FAILED"),
                    );
                    warn!(job_id = %jid, error = %err, "failed to spawn worker process");
                }
            }
        }

        if once {
            for (jid, mut child) in in_flight.drain() {
                if let Err(err) = child.wait() {
                    warn!(job_id = %jid, error = %err, "failed waiting for spawned worker");
                }
            }
            break;
        }

        if in_flight.is_empty()
            && active_views.is_empty()
            && queued_views.is_empty()
            && requeued_this_tick == 0
            && dispatched_this_tick == 0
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
