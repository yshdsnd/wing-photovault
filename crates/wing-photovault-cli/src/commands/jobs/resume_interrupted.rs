//! Fail-Closed interrupted job recovery and idempotent auto-resume (`--resume-interrupted`).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §3.
//!
//! - Stage 1 allowlist: `scan`, `verify`, `backup` with `resume_policy == ResumePolicy::Auto`.
//!   `import` / `move` and any `Manual` job are always transitioned to `Blocked`
//!   (`MANUAL_RESUME_REQUIRED` / `AUTO_RESUME_UNSUPPORTED`).
//! - Strictly validates `QueuedJobArgs`, catalog existence & `catalog_id`, storage online state,
//!   `.wing-volume-id`, `mount_probe`, and `op_group_id`-scoped `journal_pending` reconciliation.
//! - Uses `JobsDatabase::start_recovery_attempt` (OS exclusive attempt lock) so concurrent
//!   recovery callers never double-process the same interrupted job.
//! - Dry-run (`-n` / `--dry-run`) performs zero writes to `jobs.db`, catalog DB, or disks.

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::Path;
#[cfg(not(test))]
use std::process::{Command, Stdio};

#[cfg(not(test))]
use anyhow::Context;
use anyhow::Result;
use serde::Serialize;
use wing_photovault_core::config::Config;
use wing_photovault_core::ipc::IpcEndpoint;
use wing_photovault_core::safety_lock::{LockMode, LockRequest, SafetyLockDir};
use wing_photovault_db::{
    ControlRequest, Database, JobFilter, JobRecord, JobState, JobsDatabase, PauseReason,
    RecoverAction, RecoverRequest, ResourceKind, ResumePolicy,
};

use crate::cli::OutputFormat;
use crate::commands::background::try_wake_daemon;
use crate::commands::jobs::{
    canonical_catalog_path_string, verify_job_storage_resources_for_resume, QueuedJobArgs,
};
use crate::common::print_json;

const AUTO_RESUME_OP_ALLOWLIST: &[&str] = &["scan", "verify", "backup"];

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ResumeInterruptedItem {
    pub(crate) job_id: String,
    pub(crate) op_type: String,
    pub(crate) previous_state: String,
    pub(crate) next_state: String,
    pub(crate) disposition: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error_code: Option<String>,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ResumeInterruptedReport {
    pub(crate) dry_run: bool,
    pub(crate) detected_interrupted: usize,
    pub(crate) recovered_and_queued: usize,
    pub(crate) blocked: usize,
    pub(crate) skipped: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dispatch_mode: Option<String>,
    pub(crate) items: Vec<ResumeInterruptedItem>,
}

enum RecoveryCheckOutcome {
    Ready,
    Block {
        code: &'static str,
        reason: String,
    },
}

fn check_job_policy_and_args(job: &JobRecord) -> Option<RecoveryCheckOutcome> {
    if job.state == JobState::Cancelling || job.control_request == ControlRequest::Cancel {
        return Some(RecoveryCheckOutcome::Block {
            code: "CANCEL_REQUESTED",
            reason: format!(
                "job '{}' has a pending cancel request; refusing automatic resume",
                job.job_id
            ),
        });
    }
    if (job.state == JobState::Pausing || job.control_request == ControlRequest::Pause)
        && job.pause_reason != Some(PauseReason::Preempted)
    {
        return Some(RecoveryCheckOutcome::Block {
            code: "USER_PAUSE_REQUESTED",
            reason: format!(
                "job '{}' has a pending user pause request; refusing automatic resume",
                job.job_id
            ),
        });
    }
    if job.resume_policy != ResumePolicy::Auto {
        return Some(RecoveryCheckOutcome::Block {
            code: "MANUAL_RESUME_REQUIRED",
            reason: format!(
                "job '{}' has resume_policy='{}'; manual review/re-run required",
                job.job_id,
                job.resume_policy.as_str()
            ),
        });
    }
    if !AUTO_RESUME_OP_ALLOWLIST.contains(&job.op_type.as_str()) {
        return Some(RecoveryCheckOutcome::Block {
            code: "AUTO_RESUME_UNSUPPORTED",
            reason: format!(
                "op_type '{}' is not enabled for automatic interrupted recovery",
                job.op_type
            ),
        });
    }
    if let Err(err) = QueuedJobArgs::parse_and_validate(&job.args_json, &job.op_type) {
        return Some(RecoveryCheckOutcome::Block {
            code: "NON_RESUMABLE_ARGS",
            reason: format!("job '{}' cannot be re-dispatched safely: {err}", job.job_id),
        });
    }
    None
}

fn verify_catalog_identity(
    db: &Database,
    cfg: &Config,
    job: &JobRecord,
) -> Result<(), RecoveryCheckOutcome> {
    let Some(expected_id) = job
        .catalog_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(RecoveryCheckOutcome::Block {
            code: "CATALOG_MISMATCH",
            reason: "job has no recorded catalog_id to verify catalog identity".to_string(),
        });
    };
    let actual_id = db.catalog_id().map_err(|err| RecoveryCheckOutcome::Block {
        code: "CATALOG_MISMATCH",
        reason: format!("failed to read catalog_id: {err}"),
    })?;
    let Some(actual_id) = actual_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(RecoveryCheckOutcome::Block {
            code: "CATALOG_MISMATCH",
            reason: format!(
                "catalog '{}' has no recorded catalog_id",
                cfg.general.db_path.display()
            ),
        });
    };
    if actual_id != expected_id {
        return Err(RecoveryCheckOutcome::Block {
            code: "CATALOG_MISMATCH",
            reason: format!(
                "catalog_id mismatch (job expects '{expected_id}', catalog has '{actual_id}')"
            ),
        });
    }
    Ok(())
}

fn open_and_verify_catalog_ro(cfg: &Config, job: &JobRecord) -> Result<Database, RecoveryCheckOutcome> {
    if !cfg.general.db_path.exists() {
        return Err(RecoveryCheckOutcome::Block {
            code: "CATALOG_MISMATCH",
            reason: format!(
                "catalog database does not exist at '{}'",
                cfg.general.db_path.display()
            ),
        });
    }
    let cat_ro = Database::open_read_only(&cfg.general.db_path).map_err(|err| {
        RecoveryCheckOutcome::Block {
            code: "CATALOG_MISMATCH",
            reason: format!(
                "failed to open catalog '{}': {err}",
                cfg.general.db_path.display()
            ),
        }
    })?;
    verify_catalog_identity(&cat_ro, cfg, job)?;
    Ok(cat_ro)
}

fn build_recovery_lock_request(job: &JobRecord) -> LockRequest {
    let mut req = LockRequest::new().with_catalog(LockMode::Shared);
    for res in &job.resources {
        match res.kind {
            ResourceKind::Catalog => req.add_catalog(res.mode),
            ResourceKind::Storage => req.add_storage(&res.id, res.mode),
            ResourceKind::IoGroup => {}
        }
    }
    req
}

enum GroupJournalState {
    Clean,
    NeedsRecovery { open_count: usize },
    Block(RecoveryCheckOutcome),
}

fn inspect_group_journal_state(db: &Database, op_group_id: &str) -> GroupJournalState {
    let cons = match db.verify_journal_pending_consistency_for_group(op_group_id) {
        Ok(c) => c,
        Err(err) => {
            return GroupJournalState::Block(RecoveryCheckOutcome::Block {
                code: "PENDING_JOURNAL",
                reason: format!(
                    "failed to verify journal consistency for '{op_group_id}': {err}"
                ),
            });
        }
    };
    if !cons.only_in_history.is_empty() || !cons.only_in_pending.is_empty() {
        return GroupJournalState::Block(RecoveryCheckOutcome::Block {
            code: "PENDING_JOURNAL",
            reason: format!(
                "journal_history/journal_pending mismatch for '{op_group_id}' (only_in_history={:?}, only_in_pending={:?}); run `wingpv journal --recover`",
                cons.only_in_history, cons.only_in_pending
            ),
        });
    }
    if cons.open_history_ids.is_empty() && cons.pending_ids.is_empty() {
        GroupJournalState::Clean
    } else {
        GroupJournalState::NeedsRecovery {
            open_count: cons.open_history_ids.len(),
        }
    }
}

fn evaluate_and_recover_job(
    cfg: &Config,
    lock_dir: &SafetyLockDir,
    job: &JobRecord,
    dry_run: bool,
) -> RecoveryCheckOutcome {
    evaluate_and_recover_job_with_hook(cfg, lock_dir, job, dry_run, None)
}

fn evaluate_and_recover_job_with_hook(
    cfg: &Config,
    lock_dir: &SafetyLockDir,
    job: &JobRecord,
    dry_run: bool,
    before_write_open: Option<&dyn Fn()>,
) -> RecoveryCheckOutcome {
    if let Some(outcome) = check_job_policy_and_args(job) {
        return outcome;
    }

    let cat_ro = match open_and_verify_catalog_ro(cfg, job) {
        Ok(db) => db,
        Err(outcome) => return outcome,
    };

    if let Err(err) = verify_job_storage_resources_for_resume(cfg, &cat_ro, job) {
        return RecoveryCheckOutcome::Block {
            code: "STORAGE_UNAVAILABLE",
            reason: err.to_string(),
        };
    }

    let Some(op_group_id) = job
        .op_group_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return RecoveryCheckOutcome::Ready;
    };

    let open_count = match inspect_group_journal_state(&cat_ro, op_group_id) {
        GroupJournalState::Clean => return RecoveryCheckOutcome::Ready,
        GroupJournalState::Block(outcome) => return outcome,
        GroupJournalState::NeedsRecovery { open_count } => open_count,
    };

    if dry_run {
        let mut req = RecoverRequest::new(&cfg.host.id);
        req.dry_run = true;
        req.scan_tmp_files = false;
        req.op_group_id = Some(op_group_id);
        return match cat_ro.recover_journal(&req) {
            Ok(rep) => {
                if !rep.consistency.only_in_history.is_empty()
                    || !rep.consistency.only_in_pending.is_empty()
                    || !rep.reference_mismatches.is_empty()
                {
                    return RecoveryCheckOutcome::Block {
                        code: "PENDING_JOURNAL",
                        reason: format!(
                            "journal consistency/reference mismatch for '{op_group_id}' (only_in_history={:?}, only_in_pending={:?}, reference_mismatches={}); run `wingpv journal --recover`",
                            rep.consistency.only_in_history,
                            rep.consistency.only_in_pending,
                            rep.reference_mismatches.len()
                        ),
                    };
                }
                let held = rep
                    .entries
                    .iter()
                    .filter(|e| {
                        matches!(
                            e.action,
                            RecoverAction::Held | RecoverAction::SkippedAlreadyChanged
                        )
                    })
                    .count();
                if held > 0 {
                    RecoveryCheckOutcome::Block {
                        code: "PENDING_JOURNAL",
                        reason: format!(
                            "{open_count} pending journal entry(ies) for '{op_group_id}'; {held} would remain held"
                        ),
                    }
                } else {
                    RecoveryCheckOutcome::Ready
                }
            }
            Err(err) => RecoveryCheckOutcome::Block {
                code: "PENDING_JOURNAL",
                reason: format!("dry-run journal recovery failed for '{op_group_id}': {err}"),
            },
        };
    }

    drop(cat_ro);
    let _resource_guard = match lock_dir.try_acquire(&build_recovery_lock_request(job)) {
        Ok(g) => g,
        Err(err) => {
            return RecoveryCheckOutcome::Block {
                code: "LOCK_BUSY",
                reason: format!(
                    "cannot reconcile pending journal for '{op_group_id}' while locks are busy: {err}"
                ),
            };
        }
    };

    if let Some(hook) = before_write_open {
        hook();
    }

    // Re-verify catalog existence, catalog_id, and storage identity on the write handle while
    // holding the Safety Locks to guard against DB swaps between read-only check and recovery.
    if !cfg.general.db_path.exists() {
        return RecoveryCheckOutcome::Block {
            code: "CATALOG_MISMATCH",
            reason: format!(
                "catalog database does not exist at '{}'",
                cfg.general.db_path.display()
            ),
        };
    }
    let cat_rw = match Database::open(&cfg.general.db_path) {
        Ok(db) => db,
        Err(err) => {
            return RecoveryCheckOutcome::Block {
                code: "CATALOG_MISMATCH",
                reason: format!("failed to open catalog for journal recovery: {err}"),
            };
        }
    };
    if let Err(outcome) = verify_catalog_identity(&cat_rw, cfg, job) {
        return outcome;
    }
    if let Err(err) = verify_job_storage_resources_for_resume(cfg, &cat_rw, job) {
        return RecoveryCheckOutcome::Block {
            code: "STORAGE_UNAVAILABLE",
            reason: err.to_string(),
        };
    }
    match inspect_group_journal_state(&cat_rw, op_group_id) {
        GroupJournalState::Clean => return RecoveryCheckOutcome::Ready,
        GroupJournalState::Block(outcome) => return outcome,
        GroupJournalState::NeedsRecovery { .. } => {}
    }

    let mut req = RecoverRequest::new(&cfg.host.id);
    req.dry_run = false;
    req.scan_tmp_files = false;
    req.op_group_id = Some(op_group_id);
    let rep = match cat_rw.recover_journal(&req) {
        Ok(r) => r,
        Err(err) => {
            return RecoveryCheckOutcome::Block {
                code: "PENDING_JOURNAL",
                reason: format!("journal recovery failed for '{op_group_id}': {err}"),
            };
        }
    };
    if rep.readiness_after.ready && rep.readiness_after.consistency.pending_ids.is_empty() {
        RecoveryCheckOutcome::Ready
    } else {
        RecoveryCheckOutcome::Block {
            code: "PENDING_JOURNAL",
            reason: format!(
                "journal for '{op_group_id}' is not ready after recovery ({}); run `wingpv journal --recover`",
                rep.readiness_after.blocking_reasons.join("; ")
            ),
        }
    }
}

fn collect_dead_live_jobs_ro(
    jdb: &JobsDatabase,
    catalog_path: &str,
    host_id: &str,
    lock_dir: &SafetyLockDir,
) -> Result<Vec<JobRecord>> {
    let live = jdb.list_jobs(&JobFilter {
        catalog_path: Some(catalog_path.to_string()),
        states: vec![
            JobState::Running,
            JobState::Pausing,
            JobState::Cancelling,
            JobState::Recovering,
        ],
        limit: None,
    })?;
    let mut dead = Vec::new();
    for job in live {
        if job.host_id != host_id {
            continue;
        }
        let latest = jdb
            .list_attempts(&job.job_id)?
            .into_iter()
            .last();
        let alive = match latest.as_ref() {
            Some(att) => lock_dir.is_attempt_alive(&att.attempt_id).unwrap_or(true),
            None => false,
        };
        if !alive {
            dead.push(job);
        }
    }
    Ok(dead)
}

#[cfg(not(test))]
pub(crate) fn spawn_standalone_dispatcher(config_path: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current wingpv executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("--config")
        .arg(config_path)
        .arg("--quiet")
        .arg("--no-pager")
        .arg("--no-color")
        .arg("--format")
        .arg("json")
        .arg("jobs")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .context("failed to spawn standalone job dispatcher (`wingpv jobs run`)")?;
    Ok(())
}

/// Detect crashed live jobs, reconcile `op_group_id`-scoped pending journals safely, and
/// transition eligible `Interrupted` jobs to `Queued` (or `Blocked` when Fail-Closed checks fail).
pub(crate) fn run_resume_interrupted(
    config_path: &Path,
    cfg: &Config,
    jobs_db_path: &Path,
    dry_run: bool,
    no_dispatch: bool,
) -> Result<ResumeInterruptedReport> {
    let mut report = ResumeInterruptedReport {
        dry_run,
        detected_interrupted: 0,
        recovered_and_queued: 0,
        blocked: 0,
        skipped: 0,
        dispatch_mode: None,
        items: Vec::new(),
    };
    if !jobs_db_path.exists() {
        return Ok(report);
    }

    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    if dry_run {
        let jdb = JobsDatabase::open_read_only(jobs_db_path)?;
        let mut candidates =
            collect_dead_live_jobs_ro(&jdb, &catalog_path, &cfg.host.id, &lock_dir)?;
        report.detected_interrupted = candidates.len();
        let mut seen_ids: HashSet<String> = candidates.iter().map(|c| c.job_id.clone()).collect();

        let existing_interrupted = jdb.list_jobs(&JobFilter {
            catalog_path: Some(catalog_path.clone()),
            states: vec![JobState::Interrupted],
            limit: None,
        })?;
        for job in existing_interrupted {
            if job.host_id == cfg.host.id && seen_ids.insert(job.job_id.clone()) {
                candidates.push(job);
            }
        }
        candidates.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.job_id.cmp(&b.job_id)));

        for job in candidates {
            match evaluate_and_recover_job(cfg, &lock_dir, &job, true) {
                RecoveryCheckOutcome::Ready => {
                    report.recovered_and_queued += 1;
                    report.items.push(ResumeInterruptedItem {
                        job_id: job.job_id,
                        op_type: job.op_type,
                        previous_state: job.state.as_str().to_string(),
                        next_state: "queued".to_string(),
                        disposition: "would_requeue".to_string(),
                        error_code: None,
                        reason: "all Fail-Closed recovery checks passed".to_string(),
                    });
                }
                RecoveryCheckOutcome::Block { code, reason } => {
                    report.blocked += 1;
                    report.items.push(ResumeInterruptedItem {
                        job_id: job.job_id,
                        op_type: job.op_type,
                        previous_state: job.state.as_str().to_string(),
                        next_state: "blocked".to_string(),
                        disposition: "would_block".to_string(),
                        error_code: Some(code.to_string()),
                        reason,
                    });
                }
            }
        }
        return Ok(report);
    }

    let jdb = JobsDatabase::open_existing(jobs_db_path)?;
    let newly_interrupted = jdb.detect_interrupted_jobs(&catalog_path, &cfg.host.id, &lock_dir)?;
    report.detected_interrupted = newly_interrupted.len();

    let mut interrupted: Vec<JobRecord> = jdb
        .list_jobs(&JobFilter {
            catalog_path: Some(catalog_path.clone()),
            states: vec![JobState::Interrupted],
            limit: None,
        })?
        .into_iter()
        .filter(|j| j.host_id == cfg.host.id)
        .collect();
    interrupted.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.job_id.cmp(&b.job_id)));

    for job in interrupted {
        let Some((att, att_guard)) =
            jdb.try_start_recovery_attempt(&job.job_id, std::process::id(), &lock_dir)?
        else {
            report.skipped += 1;
            report.items.push(ResumeInterruptedItem {
                job_id: job.job_id,
                op_type: job.op_type,
                previous_state: "interrupted".to_string(),
                next_state: "interrupted".to_string(),
                disposition: "skipped".to_string(),
                error_code: None,
                reason: "job was claimed or transitioned concurrently".to_string(),
            });
            continue;
        };

        let fresh_job = jdb.get_job(&job.job_id)?.unwrap_or(job);
        let outcome = evaluate_and_recover_job(cfg, &lock_dir, &fresh_job, false);
        match outcome {
            RecoveryCheckOutcome::Ready => {
                jdb.finish_attempt_and_transition(
                    &fresh_job.job_id,
                    &att.attempt_id,
                    JobState::Queued,
                    None,
                    Some(0),
                    Some("recovered and re-queued by --resume-interrupted"),
                    None,
                )?;
                drop(att_guard);
                report.recovered_and_queued += 1;
                report.items.push(ResumeInterruptedItem {
                    job_id: fresh_job.job_id,
                    op_type: fresh_job.op_type,
                    previous_state: "interrupted".to_string(),
                    next_state: "queued".to_string(),
                    disposition: "requeued".to_string(),
                    error_code: None,
                    reason: "recovered and re-queued".to_string(),
                });
            }
            RecoveryCheckOutcome::Block { code, reason } => {
                jdb.finish_attempt_and_transition(
                    &fresh_job.job_id,
                    &att.attempt_id,
                    JobState::Blocked,
                    None,
                    Some(1),
                    Some(&reason),
                    Some(code),
                )?;
                drop(att_guard);
                report.blocked += 1;
                report.items.push(ResumeInterruptedItem {
                    job_id: fresh_job.job_id,
                    op_type: fresh_job.op_type,
                    previous_state: "interrupted".to_string(),
                    next_state: "blocked".to_string(),
                    disposition: "blocked".to_string(),
                    error_code: Some(code.to_string()),
                    reason,
                });
            }
        }
    }

    if report.recovered_and_queued > 0 && !no_dispatch {
        let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
        let mode = if try_wake_daemon(&endpoint) {
            "daemon".to_string()
        } else if lock_dir.is_daemon_alive().unwrap_or(false) {
            "queued_for_daemon".to_string()
        } else {
            #[cfg(not(test))]
            {
                spawn_standalone_dispatcher(config_path)?;
                "standalone_dispatcher".to_string()
            }
            #[cfg(test)]
            {
                let _ = config_path;
                "queued".to_string()
            }
        };
        report.dispatch_mode = Some(mode);
    }

    Ok(report)
}

pub(crate) fn emit_resume_interrupted_report(
    report: &ResumeInterruptedReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => print_json(report),
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(report)?);
            Ok(())
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}detected_interrupted={} requeued={} blocked={} skipped={}{}",
                report.detected_interrupted,
                report.recovered_and_queued,
                report.blocked,
                report.skipped,
                report
                    .dispatch_mode
                    .as_deref()
                    .map(|m| format!(" dispatch={m}"))
                    .unwrap_or_default()
            );
            for item in &report.items {
                let code = item
                    .error_code
                    .as_deref()
                    .map(|c| format!(" [{c}]"))
                    .unwrap_or_default();
                println!(
                    "  - {} ({}) {} -> {} ({}){}: {}",
                    item.job_id,
                    item.op_type,
                    item.previous_state,
                    item.next_state,
                    item.disposition,
                    code,
                    item.reason
                );
            }
            Ok(())
        }
    }
}
