//! Periodic schedule policy (`[schedule]` config + `jobs.db` v2 `schedule_runs` ledger).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §3, `ROADMAP.md` §6-6b.
//!
//! - Pure dry-run & read-only `status` sharing a single inspection helper (never creates a missing `jobs.db`).
//! - Pre-filters disabled, active, and non-due tasks before opening the catalog DB or starting any
//!   `BEGIN IMMEDIATE` transaction in `jobs.db`.
//! - Fails closed when `catalog_id` cannot be read (never enqueues without `catalog_id` or advances `last_triggered_at`).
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
use wing_photovault_core::platform::{parse_duration_spec, parse_schedule_interval};
use wing_photovault_core::safety_lock::{LockMode, SafetyLockDir};
use wing_photovault_db::{
    Database, JobPriority, JobResourceSpec, JobState, JobsDatabase, NewJobInput, ResourceKind,
    ResumePolicy, ScheduleRunRecord, ScheduleTriggerInput, ScheduleTriggerOutcome,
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
    pub(crate) last_job_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_outcome: Option<String>,
    pub(crate) time_due: bool,
    pub(crate) eligible: bool,
    pub(crate) due: bool,
    pub(crate) planned_outcome: String,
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

struct InspectedScheduleTask<'a> {
    task: &'a ScheduleTaskConfig,
    every_ns: i64,
    last_triggered_at: Option<i64>,
    next_due_at: Option<i64>,
    last_job_id: Option<String>,
    last_job_state: Option<JobState>,
    last_outcome: Option<String>,
    consecutive_failures: u32,
    coalesced_missed: u64,
    time_due: bool,
    eligible: bool,
    dispatch_rank: Option<usize>,
    planned_outcome: &'static str,
    active_job_id: Option<String>,
    needs_reconcile: bool,
    detail: Option<String>,
}

fn format_ns(ns: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(ns).to_rfc3339()
}

fn now_utc_ns() -> Result<i64> {
    Utc::now()
        .timestamp_nanos_opt()
        .context("current UTC timestamp overflows i64 nanoseconds")
}

/// Strictly read `catalog_meta.catalog_id` from the catalog DB (Fail Closed).
fn require_catalog_id(cfg: &Config) -> Result<String> {
    if !cfg.general.db_path.exists() {
        anyhow::bail!("catalog database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_read_only(&cfg.general.db_path).with_context(|| {
        format!(
            "failed to open catalog database '{}'",
            cfg.general.db_path.display()
        )
    })?;
    db.catalog_id()
        .with_context(|| {
            format!(
                "failed to read catalog_id from '{}'",
                cfg.general.db_path.display()
            )
        })?
        .filter(|s| !s.trim().is_empty())
        .with_context(|| {
            format!(
                "catalog database '{}' is missing catalog_meta.catalog_id",
                cfg.general.db_path.display()
            )
        })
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

fn is_active_job_state(state: JobState) -> bool {
    matches!(
        state,
        JobState::Queued
            | JobState::Running
            | JobState::Pausing
            | JobState::Paused
            | JobState::Cancelling
            | JobState::Recovering
    )
}

fn is_finalized_outcome(raw: Option<&str>) -> bool {
    matches!(raw, Some("completed" | "failed" | "cancelled"))
}

/// Single read-only inspection path shared by `schedule status`, `schedule tick --dry-run`,
/// and `evaluate_due_schedules` pre-filtering.
fn inspect_schedule_tasks<'a>(
    cfg: &'a Config,
    jobs_db: Option<&JobsDatabase>,
    catalog_path: &str,
    now_ns: i64,
) -> Result<Vec<InspectedScheduleTask<'a>>> {
    let runs_by_id: HashMap<String, ScheduleRunRecord> = match jobs_db {
        Some(db) => db
            .list_schedule_runs(catalog_path, &cfg.host.id)?
            .into_iter()
            .map(|r| (r.task_id.clone(), r))
            .collect(),
        None => HashMap::new(),
    };

    let prev_job_ids: Vec<String> = runs_by_id
        .values()
        .filter_map(|r| r.last_job_id.clone())
        .collect();
    let job_states: HashMap<String, JobState> = match jobs_db {
        Some(db) if !prev_job_ids.is_empty() => db.get_job_states_batch(&prev_job_ids)?,
        _ => HashMap::new(),
    };

    let queued_count = match jobs_db {
        Some(db) => db.count_queued_jobs(catalog_path, &cfg.host.id)?,
        None => 0,
    };
    let mut simulated_queued = queued_count;

    let mut out = Vec::with_capacity(cfg.schedule.tasks.len());
    let mut ready_indices: Vec<(usize, bool, i64, u64)> = Vec::new();
    for (idx, task) in cfg.schedule.tasks.iter().enumerate() {
        let every_ns = interval_ns(&task.every)?;
        let run = runs_by_id.get(&task.id);
        let last_triggered_at = run.and_then(|r| r.last_triggered_at);
        let next_due_at = last_triggered_at.map(|t| t.saturating_add(every_ns));
        let last_job_id = run.and_then(|r| r.last_job_id.clone());
        let last_job_state = last_job_id
            .as_deref()
            .and_then(|id| job_states.get(id).copied());
        let mut last_outcome = run.and_then(|r| r.last_outcome.clone());
        let mut consecutive_failures = run.map_or(0, |r| r.consecutive_failures);
        let stored_missed = run.map_or(0, |r| r.coalesced_missed);
        let mut active_job_id: Option<String> = None;
        let mut needs_reconcile = false;

        if let (Some(prev_id), Some(state)) = (last_job_id.as_deref(), last_job_state) {
            if is_active_job_state(state) {
                active_job_id = Some(prev_id.to_string());
            } else if !is_finalized_outcome(last_outcome.as_deref()) {
                let next_outcome = match state {
                    JobState::Completed => {
                        consecutive_failures = 0;
                        Some("completed".to_string())
                    }
                    JobState::Failed => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        Some("failed".to_string())
                    }
                    JobState::Blocked => Some("blocked".to_string()),
                    JobState::Cancelled => Some("cancelled".to_string()),
                    JobState::Interrupted => Some("interrupted".to_string()),
                    _ => last_outcome.clone(),
                };
                if next_outcome != last_outcome {
                    last_outcome = next_outcome;
                    needs_reconcile = true;
                }
            }
        }

        let (time_due, missed_if_now) = match last_triggered_at {
            None => (true, 0u64),
            Some(prev_ts) => {
                let elapsed = now_ns.saturating_sub(prev_ts);
                if elapsed < every_ns {
                    (false, 0u64)
                } else {
                    (true, ((elapsed / every_ns) as u64).saturating_sub(1))
                }
            }
        };

        let (planned_outcome, detail) = if !cfg.schedule.enabled || !task.enabled {
            ("disabled", None)
        } else if active_job_id.is_some() {
            (
                "skipped_active",
                Some("previous scheduled job is still active".to_string()),
            )
        } else if consecutive_failures >= task.max_consecutive_failures {
            (
                "skipped_max_failures",
                Some(format!(
                    "halted after {consecutive_failures}/{} consecutive failures",
                    task.max_consecutive_failures
                )),
            )
        } else if !time_due {
            ("not_due", None)
        } else {
            ready_indices.push((
                idx,
                last_triggered_at.is_some(),
                next_due_at.unwrap_or(i64::MIN),
                missed_if_now,
            ));
            ("skipped_queue_full", None)
        };

        out.push(InspectedScheduleTask {
            task,
            every_ns,
            last_triggered_at,
            next_due_at,
            last_job_id,
            last_job_state,
            last_outcome,
            consecutive_failures,
            coalesced_missed: stored_missed,
            time_due,
            eligible: false,
            dispatch_rank: None,
            planned_outcome,
            active_job_id,
            needs_reconcile,
            detail,
        });
    }

    // Allocate available queue slots fairly: never-run tasks first, then oldest `next_due_at`
    // (longest waiting), tie-breaking by config order. Shared across status, dry-run, and tick.
    ready_indices.sort_by_key(|&(idx, has_run, due_ts, _)| (has_run, due_ts, idx));
    for (rank, (idx, _, _, missed_if_now)) in ready_indices.into_iter().enumerate() {
        let item = &mut out[idx];
        item.dispatch_rank = Some(rank);
        if simulated_queued < cfg.jobs.max_queued_jobs {
            simulated_queued += 1;
            item.eligible = true;
            item.planned_outcome = "would_enqueue";
            item.coalesced_missed = missed_if_now;
            item.detail = None;
        } else {
            item.eligible = false;
            item.planned_outcome = "skipped_queue_full";
            item.detail = Some(format!(
                "queue full ({simulated_queued}/{})",
                cfg.jobs.max_queued_jobs
            ));
        }
    }
    Ok(out)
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
                if target.starts_with('-') || target.contains([':', '/', '\\']) {
                    anyhow::bail!(
                        "schedule task '{}' (op='scan') target must be a storage ID without path prefix: '{target}'",
                        task.id
                    );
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
            let to = task.to.as_deref().with_context(|| {
                format!(
                    "schedule task '{}' (op='backup') requires an explicit writable 'to' backup storage ID",
                    task.id
                )
            })?;
            if to.starts_with('-') {
                anyhow::bail!(
                    "schedule task '{}' destination 'to' must not start with '-'",
                    task.id
                );
            }
            let mut src_id: Option<&str> = None;
            if let Some(target) = task.target.as_deref() {
                if target.starts_with('-') {
                    anyhow::bail!("schedule task '{}' target must not start with '-'", task.id);
                }
                argv.push(target.to_string());
                src_id = Some(split_storage_prefix(target));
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
    let inspected = inspect_schedule_tasks(cfg, jobs_db, &catalog_path, now_ns)?;

    if dry_run {
        for item in inspected {
            report.evaluated += 1;
            if item.eligible {
                report.would_enqueue += 1;
            } else {
                report.skipped += 1;
            }
            report.tasks.push(ScheduleTaskTickResult {
                id: item.task.id.clone(),
                op: item.task.op.clone(),
                outcome: item.planned_outcome.to_string(),
                job_id: item.active_job_id,
                coalesced_missed: if item.eligible {
                    item.coalesced_missed
                } else {
                    0
                },
                next_due_at: if item.planned_outcome == "not_due" {
                    item.next_due_at.map(format_ns)
                } else {
                    None
                },
                detail: item.detail,
            });
        }
        return Ok(report);
    }

    let db = jobs_db.context("jobs_db is required when dry_run is false")?;
    let mut catalog_id_cache: Option<Result<String, String>> = None;
    let mut order: Vec<usize> = (0..inspected.len()).collect();
    order.sort_by_key(|&i| {
        (
            inspected[i].dispatch_rank.is_none(),
            inspected[i].dispatch_rank.unwrap_or(usize::MAX),
            i,
        )
    });
    let mut results_by_idx: Vec<Option<ScheduleTaskTickResult>> = vec![None; inspected.len()];

    for idx in order {
        let item = &inspected[idx];
        report.evaluated += 1;

        // Avoid opening the catalog DB or acquiring any `BEGIN IMMEDIATE` write lock for tasks
        // that are disabled, still active, or neither due nor awaiting outcome reconciliation.
        if !item.task.enabled || item.active_job_id.is_some() {
            report.skipped += 1;
            results_by_idx[idx] = Some(ScheduleTaskTickResult {
                id: item.task.id.clone(),
                op: item.task.op.clone(),
                outcome: item.planned_outcome.to_string(),
                job_id: item.active_job_id.clone(),
                coalesced_missed: 0,
                next_due_at: if item.planned_outcome == "not_due" {
                    item.next_due_at.map(format_ns)
                } else {
                    None
                },
                detail: item.detail.clone(),
            });
            continue;
        }

        // For non-eligible tasks (not_due / skipped_max_failures / skipped_queue_full), NEVER call
        // `try_trigger_scheduled_task` — only reconcile outcome if needed so a skipped predecessor
        // cannot accidentally let a queued-out successor insert a job without `catalog_id`.
        if !item.eligible {
            if item.needs_reconcile {
                db.reconcile_scheduled_task(&catalog_path, &cfg.host.id, &item.task.id, now_ns)?;
            }
            report.skipped += 1;
            results_by_idx[idx] = Some(ScheduleTaskTickResult {
                id: item.task.id.clone(),
                op: item.task.op.clone(),
                outcome: item.planned_outcome.to_string(),
                job_id: item.active_job_id.clone(),
                coalesced_missed: 0,
                next_due_at: if item.planned_outcome == "not_due" {
                    item.next_due_at.map(format_ns)
                } else {
                    None
                },
                detail: item.detail.clone(),
            });
            continue;
        }

        // Only require `catalog_id` when we are actually going to enqueue a job (Fail Closed:
        // temporary catalog read errors must never enqueue an unvalidated job or advance `last_triggered_at`).
        let cached = catalog_id_cache
            .get_or_insert_with(|| require_catalog_id(cfg).map_err(|e| e.to_string()));
        let catalog_id = match cached {
            Ok(id) => Some(id.clone()),
            Err(err_msg) => {
                if item.needs_reconcile {
                    db.reconcile_scheduled_task(
                        &catalog_path,
                        &cfg.host.id,
                        &item.task.id,
                        now_ns,
                    )?;
                }
                report.skipped += 1;
                results_by_idx[idx] = Some(ScheduleTaskTickResult {
                    id: item.task.id.clone(),
                    op: item.task.op.clone(),
                    outcome: "skipped_catalog_unavailable".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some(err_msg.clone()),
                });
                continue;
            }
        };

        let job = build_scheduled_job_input(cfg, &catalog_path, catalog_id, item.task)?;
        let outcome = db.try_trigger_scheduled_task(&ScheduleTriggerInput {
            task_id: item.task.id.clone(),
            every_ns: item.every_ns,
            max_consecutive_failures: item.task.max_consecutive_failures,
            max_queued_jobs: cfg.jobs.max_queued_jobs,
            now_ns,
            job,
        })?;
        results_by_idx[idx] = Some(match outcome {
            ScheduleTriggerOutcome::Enqueued {
                job_id,
                coalesced_missed,
            } => {
                report.enqueued += 1;
                ScheduleTaskTickResult {
                    id: item.task.id.clone(),
                    op: item.task.op.clone(),
                    outcome: "enqueued".to_string(),
                    job_id: Some(job_id),
                    coalesced_missed,
                    next_due_at: None,
                    detail: None,
                }
            }
            ScheduleTriggerOutcome::NotDue { next_due_at } => {
                report.skipped += 1;
                ScheduleTaskTickResult {
                    id: item.task.id.clone(),
                    op: item.task.op.clone(),
                    outcome: "not_due".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: Some(format_ns(next_due_at)),
                    detail: None,
                }
            }
            ScheduleTriggerOutcome::SkippedActive { job_id } => {
                report.skipped += 1;
                ScheduleTaskTickResult {
                    id: item.task.id.clone(),
                    op: item.task.op.clone(),
                    outcome: "skipped_active".to_string(),
                    job_id: Some(job_id),
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some("previous scheduled job is still active".to_string()),
                }
            }
            ScheduleTriggerOutcome::SkippedMaxFailures {
                consecutive_failures,
            } => {
                report.skipped += 1;
                ScheduleTaskTickResult {
                    id: item.task.id.clone(),
                    op: item.task.op.clone(),
                    outcome: "skipped_max_failures".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some(format!(
                        "halted after {consecutive_failures}/{} consecutive failures",
                        item.task.max_consecutive_failures
                    )),
                }
            }
            ScheduleTriggerOutcome::SkippedQueueFull {
                queued_count,
                max_queued_jobs,
            } => {
                report.skipped += 1;
                ScheduleTaskTickResult {
                    id: item.task.id.clone(),
                    op: item.task.op.clone(),
                    outcome: "skipped_queue_full".to_string(),
                    job_id: None,
                    coalesced_missed: 0,
                    next_due_at: None,
                    detail: Some(format!("queue full ({queued_count}/{max_queued_jobs})")),
                }
            }
        });
    }
    report.tasks = results_by_idx.into_iter().flatten().collect();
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
            let now_ns = now_utc_ns()?;
            let inspected = if jobs_db_path.exists() {
                let db = JobsDatabase::open_read_only(&jobs_db_path)?;
                inspect_schedule_tasks(&cfg, Some(&db), &catalog_path, now_ns)?
            } else {
                inspect_schedule_tasks(&cfg, None, &catalog_path, now_ns)?
            };
            let items: Vec<ScheduleTaskStatus> = inspected
                .into_iter()
                .map(|it| ScheduleTaskStatus {
                    id: it.task.id.clone(),
                    op: it.task.op.clone(),
                    enabled: it.task.enabled,
                    every: it.task.every.clone(),
                    target: it.task.target.clone(),
                    to: it.task.to.clone(),
                    max_consecutive_failures: it.task.max_consecutive_failures,
                    consecutive_failures: it.consecutive_failures,
                    coalesced_missed: it.coalesced_missed,
                    last_triggered_at: it.last_triggered_at.map(format_ns),
                    next_due_at: it.next_due_at.map(format_ns),
                    last_job_id: it.last_job_id,
                    last_job_state: it.last_job_state.map(|s| s.as_str().to_string()),
                    last_outcome: it.last_outcome,
                    time_due: it.time_due,
                    eligible: it.eligible,
                    due: it.eligible,
                    planned_outcome: it.planned_outcome.to_string(),
                })
                .collect();
            match format {
                OutputFormat::Json => print_json(&items)?,
                OutputFormat::Jsonl => print_json_lines(&items)?,
                OutputFormat::Text => {
                    if items.is_empty() {
                        println!("no scheduled tasks configured in [schedule]");
                    } else {
                        for it in &items {
                            println!(
                                "[{}] op={} every={} enabled={} time_due={} eligible={} planned={} failures={}/{} missed={} last={} next={}",
                                it.id,
                                it.op,
                                it.every,
                                it.enabled,
                                it.time_due,
                                it.eligible,
                                it.planned_outcome,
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
