//! Periodic schedule policy (`[schedule]` config + `jobs.db` v2 `schedule_runs` ledger).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §3, `ROADMAP.md` §6-6b.
//!
//! - Pure dry-run & read-only `status` (never creates a missing `jobs.db`).
//! - Overlap prevention, offline/sleep coalescing to at most 1 queued job per task,
//!   consecutive failure halt (`max_consecutive_failures`), and queue backpressure.
//! - Zero shell invocation: always builds allowlisted `QueuedJobArgs` (`schema_version = 1`).

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use wing_photovault_core::config::{Config, ScheduleTaskConfig};
use wing_photovault_core::ipc::IpcEndpoint;
use wing_photovault_core::model::{BackupMode, StorageTier};
use wing_photovault_core::platform::{parse_duration_spec, parse_schedule_interval};
use wing_photovault_core::safety_lock::{LockMode, SafetyLockDir};
use wing_photovault_db::{
    Database, JobFilter, JobPriority, JobResourceSpec, JobState, JobsDatabase, NewJobInput,
    ResourceKind, ResumePolicy, ScheduleRunRecord, ScheduleTriggerInput, ScheduleTriggerOutcome,
};

use crate::cli::{OutputFormat, ScheduleArgs, ScheduleSubcommand};
use crate::commands::background::try_wake_daemon;
use crate::commands::jobs::{
    canonical_catalog_path_string, resolve_jobs_db_path, QueuedJobArgs,
    QUEUED_JOB_ARGS_SCHEMA_VERSION,
};
use crate::common::{print_json, print_json_lines};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ScheduleTaskStatus {
    pub(crate) id: String,
    pub(crate) op: String,
    pub(crate) enabled: bool,
    pub(crate) every: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) to: Option<String>,
    pub(crate) max_consecutive_failures: u32,
    pub(crate) consecutive_failures: u32,
    pub(crate) coalesced_missed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_triggered_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_due_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_outcome: Option<String>,
    pub(crate) due: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ScheduleTaskTickResult {
    pub(crate) id: String,
    pub(crate) op: String,
    pub(crate) outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) job_id: Option<String>,
    pub(crate) coalesced_missed: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_due_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct ScheduleTickReport {
    pub(crate) dry_run: bool,
    pub(crate) schedule_enabled: bool,
    pub(crate) evaluated: usize,
    pub(crate) enqueued: usize,
    pub(crate) would_enqueue: usize,
    pub(crate) skipped: usize,
    pub(crate) dispatch_mode: String,
    pub(crate) tasks: Vec<ScheduleTaskTickResult>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ScheduleResetReport {
    pub(crate) task_id: String,
    pub(crate) reset: bool,
}

fn format_ns(ns: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(ns).to_rfc3339()
}

fn now_utc_ns() -> Result<i64> {
    Utc::now()
        .timestamp_nanos_opt()
        .context("current UTC timestamp overflows i64 nanoseconds")
}

fn read_catalog_id(cfg: &Config) -> Option<String> {
    if !cfg.general.db_path.exists() {
        return None;
    }
    Database::open_read_only(&cfg.general.db_path)
        .ok()
        .and_then(|db| db.catalog_id().ok().flatten())
}

fn interval_ns(raw: &str) -> Result<i64> {
    let dur = parse_schedule_interval(raw)
        .map_err(|e| anyhow::anyhow!("invalid schedule interval '{raw}': {e}"))?;
    let ns = dur.as_nanos();
    i64::try_from(ns).map_err(|_| anyhow::anyhow!("schedule interval '{raw}' overflows i64 ns"))
}

fn split_storage_prefix(target: &str) -> &str {
    target.split(':').next().unwrap_or(target)
}

/// Build a validated, allowlisted `NewJobInput` for a configured periodic task.
pub(crate) fn build_scheduled_job_input(
    cfg: &Config,
    catalog_path: &str,
    catalog_id: Option<String>,
    task: &ScheduleTaskConfig,
) -> Result<NewJobInput> {
    let op = task.op.as_str();
    let mut argv = vec![op.to_string()];
    let mut resources = vec![JobResourceSpec {
        kind: ResourceKind::Catalog,
        id: "catalog".to_string(),
        mode: LockMode::Shared,
    }];

    match op {
        "scan" => {
            if let Some(target) = task.target.as_deref() {
                if target.starts_with('-') {
                    anyhow::bail!("schedule task '{}' target must not start with '-'", task.id);
                }
                argv.push(target.to_string());
                resources.push(JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: target.to_string(),
                    mode: LockMode::Exclusive,
                });
            } else {
                for st in &cfg.storages {
                    resources.push(JobResourceSpec {
                        kind: ResourceKind::Storage,
                        id: st.id.clone(),
                        mode: LockMode::Exclusive,
                    });
                }
            }
            if task.full {
                argv.push("--full".to_string());
            }
        }
        "verify" => {
            if let Some(target) = task.target.as_deref() {
                if target.starts_with('-') {
                    anyhow::bail!("schedule task '{}' target must not start with '-'", task.id);
                }
                argv.push(target.to_string());
                resources.push(JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: split_storage_prefix(target).to_string(),
                    mode: LockMode::Shared,
                });
            } else {
                for st in &cfg.storages {
                    resources.push(JobResourceSpec {
                        kind: ResourceKind::Storage,
                        id: st.id.clone(),
                        mode: LockMode::Shared,
                    });
                }
            }
            if let Some(days) = task.older_than_days {
                argv.push(format!("--older-than-days={days}"));
            }
        }
        "backup" => {
            let mut src_id: Option<&str> = None;
            if let Some(target) = task.target.as_deref() {
                if target.starts_with('-') {
                    anyhow::bail!("schedule task '{}' target must not start with '-'", task.id);
                }
                argv.push(target.to_string());
                src_id = Some(split_storage_prefix(target));
            }
            if let Some(to) = task.to.as_deref() {
                if to.starts_with('-') {
                    anyhow::bail!("schedule task '{}' destination 'to' must not start with '-'", task.id);
                }
                argv.push(format!("--to={to}"));
                resources.push(JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: to.to_string(),
                    mode: LockMode::Exclusive,
                });
                if let Some(sid) = src_id.filter(|&id| id != to) {
                    resources.push(JobResourceSpec {
                        kind: ResourceKind::Storage,
                        id: sid.to_string(),
                        mode: LockMode::Shared,
                    });
                }
            } else {
                for st in &cfg.storages {
                    if st.tier == StorageTier::Backup
                        && st.backup_mode == BackupMode::Managed
                        && !st.sealed
                    {
                        resources.push(JobResourceSpec {
                            kind: ResourceKind::Storage,
                            id: st.id.clone(),
                            mode: LockMode::Exclusive,
                        });
                    }
                }
                if let Some(sid) = src_id {
                    if !resources
                        .iter()
                        .any(|r| r.kind == ResourceKind::Storage && r.id == sid)
                    {
                        resources.push(JobResourceSpec {
                            kind: ResourceKind::Storage,
                            id: sid.to_string(),
                            mode: LockMode::Shared,
                        });
                    }
                }
            }
        }
        other => anyhow::bail!("unsupported schedule task op '{other}'"),
    }

    if let Some(n) = task.cooldown_every.filter(|&v| v > 0) {
        argv.push(format!("--cooldown-every={n}"));
    }
    if let Some(secs) = task.cooldown_secs.filter(|&v| v > 0) {
        argv.push(format!("--cooldown-secs={secs}"));
    }
    if let Some(raw_dur) = task.max_duration.as_deref() {
        let dur = parse_duration_spec(raw_dur)
            .map_err(|e| anyhow::anyhow!("invalid max_duration '{raw_dur}': {e}"))?;
        argv.push(format!("--max-duration={}s", dur.as_secs().max(1)));
    }
    if task.ac_power_only {
        argv.push("--ac-power-only".to_string());
    }

    let args_json = serde_json::to_string(&QueuedJobArgs {
        schema_version: QUEUED_JOB_ARGS_SCHEMA_VERSION,
        argv,
    })?;
    // Validate against the exact allowlist/blocklist enforced by the dispatcher.
    let _ = QueuedJobArgs::parse_and_validate(&args_json, op)?;

    let priority = if op == "backup" {
        JobPriority::Normal
    } else {
        JobPriority::Low
    };
    Ok(NewJobInput {
        catalog_path: catalog_path.to_string(),
        catalog_id,
        host_id: cfg.host.id.clone(),
        op_type: op.to_string(),
        op_group_id: None,
        args_json,
        priority,
        resume_policy: ResumePolicy::Auto,
        resources,
    })
}

/// Evaluate all configured periodic tasks against `jobs.db`.
/// When `dry_run` is `true`, performs strictly read-only evaluation (and accepts `jobs_db = None`
/// when `jobs.db` has not been created yet).
pub(crate) fn evaluate_due_schedules(
    cfg: &Config,
    jobs_db: Option<&JobsDatabase>,
    now_ns: i64,
    dry_run: bool,
) -> Result<ScheduleTickReport> {
    let mut report = ScheduleTickReport {
        dry_run,
        schedule_enabled: cfg.schedule.enabled,
        dispatch_mode: if dry_run { "none" } else { "pending" }.to_string(),
        ..Default::default()
    };
    if !cfg.schedule.enabled || cfg.schedule.tasks.is_empty() {
        return Ok(report);
    }

    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let catalog_id = if dry_run {
        None
    } else {
        read_catalog_id(cfg)
    };

    if dry_run {
        let runs_by_id: HashMap<String, ScheduleRunRecord> = match jobs_db {
            Some(db) => db
                .list_schedule_runs(&catalog_path, &cfg.host.id)?
                .into_iter()
                .map(|r| (r.task_id.clone(), r))
                .collect(),
            None => HashMap::new(),
        };
        let queued_count = match jobs_db {
            Some(db) => db
                .list_jobs(&JobFilter {
                    catalog_path: Some(catalog_path.clone()),
                    states: vec![JobState::Queued],
                    limit: None,
                })?
                .into_iter()
                .filter(|j| j.host_id == cfg.host.id)
                .count(),
            None => 0,
        };
        let mut simulated_queued = queued_count;

        for task in &cfg.schedule.tasks {
            report.evaluated += 1;
            if !task.enabled {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "disabled".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: None,
                });
                continue;
            }
            let every_ns = interval_ns(&task.every)?;
            let run = runs_by_id.get(&task.id);
            let mut consecutive_failures = run.map_or(0, |r| r.consecutive_failures);
            let last_outcome = run.and_then(|r| r.last_outcome.as_deref());
            let mut active_job_id: Option<String> = None;

            if let (Some(db), Some(prev_id)) = (jobs_db, run.and_then(|r| r.last_job_id.as_deref()))
            {
                if let Some(prev_job) = db.get_job(prev_id)? {
                    if matches!(
                        prev_job.state,
                        JobState::Queued
                            | JobState::Running
                            | JobState::Pausing
                            | JobState::Paused
                            | JobState::Cancelling
                            | JobState::Recovering
                    ) {
                        active_job_id = Some(prev_id.to_string());
                    } else if last_outcome.is_none() {
                        match prev_job.state {
                            JobState::Completed => consecutive_failures = 0,
                            JobState::Failed => {
                                consecutive_failures = consecutive_failures.saturating_add(1)
                            }
                            _ => {}
                        }
                    }
                }
            }

            if let Some(job_id) = active_job_id {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "skipped_active".to_string(),
                    job_id: Some(job_id),
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some("previous scheduled job is still active".to_string()),
                });
                continue;
            }
            if consecutive_failures >= task.max_consecutive_failures {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "skipped_max_failures".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some(format!(
                        "halted after {consecutive_failures}/{} consecutive failures",
                        task.max_consecutive_failures
                    )),
                });
                continue;
            }
            let coalesced_missed = if let Some(prev_ts) = run.and_then(|r| r.last_triggered_at) {
                let elapsed = now_ns.saturating_sub(prev_ts);
                if elapsed < every_ns {
                    report.skipped += 1;
                    report.tasks.push(ScheduleTaskTickResult {
                        id: task.id.clone(),
                        op: task.op.clone(),
                        outcome: "not_due".to_string(),
                        job_id: None,
                        coalesced_missed: 0,
                        next_due_at: Some(format_ns(prev_ts.saturating_add(every_ns))),
                        detail: None,
                    });
                    continue;
                }
                ((elapsed / every_ns) as u64).saturating_sub(1)
            } else {
                0
            };
            if simulated_queued >= cfg.jobs.max_queued_jobs {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "skipped_queue_full".to_string(),
                    job_id: None,
                    coalesced_missed,
                    next_due_at: None,
                    detail: Some(format!(
                        "queue full ({simulated_queued}/{})",
                        cfg.jobs.max_queued_jobs
                    )),
                });
                continue;
            }
            simulated_queued += 1;
            report.would_enqueue += 1;
            report.tasks.push(ScheduleTaskTickResult {
                id: task.id.clone(),
                op: task.op.clone(),
                outcome: "would_enqueue".to_string(),
                job_id: None,
                coalesced_missed,
                next_due_at: None,
                detail: None,
            });
        }
        return Ok(report);
    }

    let db = jobs_db.context("jobs_db is required when dry_run is false")?;
    for task in &cfg.schedule.tasks {
        report.evaluated += 1;
        if !task.enabled {
            report.skipped += 1;
            report.tasks.push(ScheduleTaskTickResult {
                id: task.id.clone(),
                op: task.op.clone(),
                outcome: "disabled".to_string(),
                job_id: None,
                coalesced_missed: 0,
                next_due_at: None,
                detail: None,
            });
            continue;
        }
        let every_ns = interval_ns(&task.every)?;
        let job = build_scheduled_job_input(cfg, &catalog_path, catalog_id.clone(), task)?;
        let outcome = db.try_trigger_scheduled_task(&ScheduleTriggerInput {
            task_id: task.id.clone(),
            every_ns,
            max_consecutive_failures: task.max_consecutive_failures,
            max_queued_jobs: cfg.jobs.max_queued_jobs,
            now_ns,
            job,
        })?;
        match outcome {
            ScheduleTriggerOutcome::Enqueued {
                job_id,
                coalesced_missed,
            } => {
                report.enqueued += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "enqueued".to_string(),
                    job_id: Some(job_id),
                    coalesced_missed,
                    next_due_at: None,
                    detail: None,
                });
            }
            ScheduleTriggerOutcome::NotDue { next_due_at } => {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "not_due".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: Some(format_ns(next_due_at)),
                    detail: None,
                });
            }
            ScheduleTriggerOutcome::SkippedActive { job_id } => {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "skipped_active".to_string(),
                    job_id: Some(job_id),
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some("previous scheduled job is still active".to_string()),
                });
            }
            ScheduleTriggerOutcome::SkippedMaxFailures {
                consecutive_failures,
            } => {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "skipped_max_failures".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some(format!(
                        "halted after {consecutive_failures}/{} consecutive failures",
                        task.max_consecutive_failures
                    )),
                });
            }
            ScheduleTriggerOutcome::SkippedQueueFull {
                queued_count,
                max_queued_jobs,
            } => {
                report.skipped += 1;
                report.tasks.push(ScheduleTaskTickResult {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    outcome: "skipped_queue_full".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some(format!("queue full ({queued_count}/{max_queued_jobs})")),
                });
            }
        }
    }
    Ok(report)
}

pub(crate) fn cmd_schedule(
    config_path: &Path,
    args: &ScheduleArgs,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let jobs_db_path = resolve_jobs_db_path(&cfg);

    match &args.subcommand {
        ScheduleSubcommand::Status => {
            let runs_by_id: HashMap<String, ScheduleRunRecord> = if jobs_db_path.exists() {
                let db = JobsDatabase::open_read_only(&jobs_db_path)?;
                db.list_schedule_runs(&catalog_path, &cfg.host.id)?
                    .into_iter()
                    .map(|r| (r.task_id.clone(), r))
                    .collect()
            } else {
                HashMap::new()
            };
            let now_ns = now_utc_ns()?;
            let mut items = Vec::with_capacity(cfg.schedule.tasks.len());
            for task in &cfg.schedule.tasks {
                let every_ns = interval_ns(&task.every)?;
                let run = runs_by_id.get(&task.id);
                let next_due_ns = run
                    .and_then(|r| r.last_triggered_at)
                    .map(|t| t.saturating_add(every_ns));
                let due = cfg.schedule.enabled
                    && task.enabled
                    && run.map_or(0, |r| r.consecutive_failures) < task.max_consecutive_failures
                    && next_due_ns.is_none_or(|d| now_ns >= d);
                items.push(ScheduleTaskStatus {
                    id: task.id.clone(),
                    op: task.op.clone(),
                    enabled: task.enabled,
                    every: task.every.clone(),
                    target: task.target.clone(),
                    to: task.to.clone(),
                    max_consecutive_failures: task.max_consecutive_failures,
                    consecutive_failures: run.map_or(0, |r| r.consecutive_failures),
                    coalesced_missed: run.map_or(0, |r| r.coalesced_missed),
                    last_triggered_at: run.and_then(|r| r.last_triggered_at).map(format_ns),
                    next_due_at: next_due_ns.map(format_ns),
                    last_job_id: run.and_then(|r| r.last_job_id.clone()),
                    last_outcome: run.and_then(|r| r.last_outcome.clone()),
                    due,
                });
            }
            match format {
                OutputFormat::Json => print_json(&items)?,
                OutputFormat::Jsonl => print_json_lines(&items)?,
                OutputFormat::Text => {
                    if items.is_empty() {
                        println!("no scheduled tasks configured in [schedule]");
                    } else {
                        for it in &items {
                            println!(
                                "[{}] op={} every={} enabled={} due={} failures={}/{} missed={} last={} next={}",
                                it.id,
                                it.op,
                                it.every,
                                it.enabled,
                                it.due,
                                it.consecutive_failures,
                                it.max_consecutive_failures,
                                it.coalesced_missed,
                                it.last_outcome.as_deref().unwrap_or("-"),
                                it.next_due_at.as_deref().unwrap_or("now"),
                            );
                        }
                    }
                }
            }
            Ok(())
        }
        ScheduleSubcommand::Tick {
            dry_run,
            no_dispatch,
        } => {
            let now_ns = now_utc_ns()?;
            let mut report = if *dry_run {
                if jobs_db_path.exists() {
                    let db = JobsDatabase::open_read_only(&jobs_db_path)?;
                    evaluate_due_schedules(&cfg, Some(&db), now_ns, true)?
                } else {
                    evaluate_due_schedules(&cfg, None, now_ns, true)?
                }
            } else {
                if !cfg.general.db_path.exists() {
                    anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
                }
                let db = JobsDatabase::open_or_create(&jobs_db_path)?;
                evaluate_due_schedules(&cfg, Some(&db), now_ns, false)?
            };
            if !*dry_run {
                report.dispatch_mode = if *no_dispatch || report.enqueued == 0 {
                    "none".to_string()
                } else {
                    let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
                    if try_wake_daemon(&endpoint) {
                        "daemon".to_string()
                    } else if SafetyLockDir::for_catalog_db(&cfg.general.db_path)
                        .ok()
                        .and_then(|d| d.is_daemon_alive().ok())
                        .unwrap_or(false)
                    {
                        "queued_for_daemon".to_string()
                    } else {
                        #[cfg(not(test))]
                        {
                            crate::commands::jobs::spawn_standalone_dispatcher(config_path)?;
                            "standalone_dispatcher".to_string()
                        }
                        #[cfg(test)]
                        {
                            "queued".to_string()
                        }
                    }
                };
            }
            match format {
                OutputFormat::Json => print_json(&report)?,
                OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
                OutputFormat::Text => {
                    let prefix = if report.dry_run { "[dry-run] " } else { "" };
                    println!(
                        "{prefix}schedule tick: enabled={} evaluated={} enqueued={} would_enqueue={} skipped={} dispatch={}",
                        report.schedule_enabled,
                        report.evaluated,
                        report.enqueued,
                        report.would_enqueue,
                        report.skipped,
                        report.dispatch_mode
                    );
                    for t in &report.tasks {
                        println!(
                            "  - [{}] {} outcome={} missed={}{}",
                            t.id,
                            t.op,
                            t.outcome,
                            t.coalesced_missed,
                            t.job_id
                                .as_deref()
                                .map(|id| format!(" job_id={id}"))
                                .unwrap_or_default()
                        );
                    }
                }
            }
            Ok(())
        }
        ScheduleSubcommand::Reset { task_id } => {
            if !cfg.schedule.tasks.iter().any(|t| &t.id == task_id) {
                anyhow::bail!("schedule task '{task_id}' is not configured in [schedule]");
            }
            let reset = if jobs_db_path.exists() {
                let db = JobsDatabase::open_existing(&jobs_db_path)?;
                db.reset_schedule_failures(&catalog_path, &cfg.host.id, task_id)?
            } else {
                false
            };
            let report = ScheduleResetReport {
                task_id: task_id.clone(),
                reset,
            };
            match format {
                OutputFormat::Json => print_json(&report)?,
                OutputFormat::Jsonl => println!("{}", serde_json::to_string(&report)?),
                OutputFormat::Text => {
                    println!(
                        "schedule reset task={} reset={}",
                        report.task_id, report.reset
                    );
                }
            }
            Ok(())
        }
    }
}
