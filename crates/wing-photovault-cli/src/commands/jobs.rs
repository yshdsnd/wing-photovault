use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use wing_photovault_core::config::Config;
use wing_photovault_core::progress::{JobEvent, JobEventType};
use wing_photovault_core::safety_lock::SafetyLockDir;
use wing_photovault_db::{
    ControlRequest, JobAttempt, JobFilter, JobRecord, JobState, JobsDatabase, PauseReason,
};

use crate::cli::{JobsArgs, JobsSubcommand, OutputFormat};
use crate::common::{human_bytes, print_json, print_json_lines};

/// Resolve the `jobs.db` path from `[jobs].db_path` or adjacent to `[general].db_path`.
pub(crate) fn resolve_jobs_db_path(cfg: &Config) -> PathBuf {
    cfg.jobs
        .db_path
        .clone()
        .unwrap_or_else(|| JobsDatabase::default_path_for_catalog(&cfg.general.db_path))
}

/// Normalize catalog path string consistently for `jobs.catalog_path` matching.
pub(crate) fn canonical_catalog_path_string(catalog_db_path: &Path) -> String {
    match std::fs::canonicalize(catalog_db_path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => catalog_db_path.to_string_lossy().into_owned(),
    }
}

#[derive(Debug, Clone, Serialize)]
struct JobDetailOutput {
    job: JobRecord,
    attempts: Vec<JobAttempt>,
}

#[derive(Debug, Clone, Serialize)]
struct JobControlOutput {
    job_id: String,
    action: String,
    state: JobState,
}

#[derive(Debug, Clone, Serialize)]
struct JobPurgeOutput {
    dry_run: bool,
    older_than_days: u32,
    keep_recent: usize,
    purged: u64,
}

pub(crate) fn cmd_jobs(
    config_path: &Path,
    args: &JobsArgs,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    let jobs_db_path = resolve_jobs_db_path(&cfg);

    match &args.subcommand {
        None => cmd_jobs_list(&cfg, &jobs_db_path, args, format),
        Some(JobsSubcommand::Show { job_id }) => {
            cmd_jobs_show(&jobs_db_path, job_id, format)
        }
        Some(JobsSubcommand::Follow {
            job_id,
            interval_ms,
        }) => cmd_jobs_follow(&jobs_db_path, job_id, *interval_ms, format),
        Some(JobsSubcommand::Pause { job_id }) => {
            cmd_jobs_control(&jobs_db_path, job_id, ControlRequest::Pause, format)
        }
        Some(JobsSubcommand::Cancel { job_id }) => {
            cmd_jobs_control(&jobs_db_path, job_id, ControlRequest::Cancel, format)
        }
        Some(JobsSubcommand::Resume { job_id }) => {
            cmd_jobs_resume(&jobs_db_path, job_id, format)
        }
        Some(JobsSubcommand::Purge {
            older_than_days,
            keep,
            dry_run,
        }) => cmd_jobs_purge(&cfg, &jobs_db_path, *older_than_days, *keep, *dry_run, format),
    }
}

fn cmd_jobs_list(
    cfg: &Config,
    jobs_db_path: &Path,
    args: &JobsArgs,
    format: OutputFormat,
) -> Result<()> {
    if !jobs_db_path.exists() {
        return emit_job_list(&[], format);
    }

    let catalog_path_str = canonical_catalog_path_string(&cfg.general.db_path);
    let jdb = if args.detect_interrupted {
        let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let db = JobsDatabase::open_or_create(jobs_db_path)?;
        let _ = db.detect_interrupted_jobs(&catalog_path_str, &cfg.host.id, &lock_dir)?;
        db
    } else {
        JobsDatabase::open_read_only(jobs_db_path)?
    };

    let mut states = Vec::new();
    for raw in &args.state {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            states.push(JobState::parse(part)?);
        }
    }
    if states.is_empty() && !args.all {
        states = vec![
            JobState::Queued,
            JobState::Running,
            JobState::Pausing,
            JobState::Paused,
            JobState::Cancelling,
            JobState::Interrupted,
            JobState::Recovering,
            JobState::Blocked,
        ];
    }

    let filter = JobFilter {
        catalog_path: if args.all_catalogs {
            None
        } else {
            Some(catalog_path_str)
        },
        states,
        limit: if args.limit == 0 {
            None
        } else {
            Some(args.limit)
        },
    };
    let jobs = jdb.list_jobs(&filter)?;
    emit_job_list(&jobs, format)
}

fn emit_job_list(jobs: &[JobRecord], format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => print_json(jobs),
        OutputFormat::Jsonl => print_json_lines(jobs),
        OutputFormat::Text => {
            if jobs.is_empty() {
                println!("No matching jobs.");
                return Ok(());
            }
            for j in jobs {
                let progress = match j.progress_total {
                    Some(total) if total > 0 => format!(
                        "{}/{} {}",
                        j.progress_done,
                        total,
                        j.progress_unit.as_deref().unwrap_or("")
                    )
                    .trim()
                    .to_string(),
                    _ => format!(
                        "{} {}",
                        j.progress_done,
                        j.progress_unit.as_deref().unwrap_or("")
                    )
                    .trim()
                    .to_string(),
                };
                let rate = j
                    .rate_bps
                    .map(|bps| format!(" ({}/s)", human_bytes(bps)))
                    .unwrap_or_default();
                let eta = j
                    .eta_secs
                    .map(|s| format!(" ETA {s}s"))
                    .unwrap_or_default();
                println!(
                    "{} [{}] op={} priority={} progress={}{}{}",
                    j.job_id,
                    j.state.as_str(),
                    j.op_type,
                    j.priority.as_str(),
                    progress,
                    rate,
                    eta
                );
            }
            Ok(())
        }
    }
}

fn cmd_jobs_show(jobs_db_path: &Path, job_id: &str, format: OutputFormat) -> Result<()> {
    if !jobs_db_path.exists() {
        anyhow::bail!("job ledger does not exist yet: {}", jobs_db_path.display());
    }
    let jdb = JobsDatabase::open_read_only(jobs_db_path)?;
    let job = jdb
        .get_job(job_id)?
        .ok_or_else(|| anyhow::anyhow!("job not found: {job_id}"))?;
    let attempts = jdb.list_attempts(job_id)?;
    let out = JobDetailOutput { job, attempts };

    match format {
        OutputFormat::Json => print_json(&out),
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        OutputFormat::Text => {
            let j = &out.job;
            println!("Job ID:         {}", j.job_id);
            println!("State:          {}", j.state.as_str());
            if let Some(reason) = j.pause_reason {
                println!("Pause Reason:   {}", reason.as_str());
            }
            println!("Control Req:    {}", j.control_request.as_str());
            println!("Operation:      {}", j.op_type);
            println!("Priority:       {}", j.priority.as_str());
            println!("Resume Policy:  {}", j.resume_policy.as_str());
            println!("Catalog Path:   {}", j.catalog_path);
            if let Some(ref cid) = j.catalog_id {
                println!("Catalog ID:     {cid}");
            }
            if let Some(ref gid) = j.op_group_id {
                println!("Op Group ID:    {gid}");
            }
            if let Some(ref phase) = j.phase {
                println!("Phase:          {phase}");
            }
            println!(
                "Progress:       {} / {} ({})",
                j.progress_done,
                j.progress_total
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".into()),
                human_bytes(j.bytes_done)
            );
            if let Some(ref msg) = j.message {
                println!("Message:        {msg}");
            }
            if let Some(ref code) = j.error_code {
                println!("Error Code:     {code}");
            }
            if !j.resources.is_empty() {
                println!("Resources:");
                for r in &j.resources {
                    println!("  - {}:{} ({})", r.kind.as_str(), r.id, r.mode.as_str());
                }
            }
            println!("Attempts ({}):", out.attempts.len());
            for a in &out.attempts {
                println!(
                    "  #{} {} pid={} exit={}",
                    a.attempt_no,
                    a.attempt_id,
                    a.pid,
                    a.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-".into())
                );
            }
            Ok(())
        }
    }
}

fn job_record_to_event(job: &JobRecord, event_type: JobEventType, seq: u64) -> JobEvent {
    let mut ev = JobEvent::new(event_type, seq, &job.job_id, &job.op_type);
    ev.state = Some(job.state.as_str().to_string());
    ev.phase = job.phase.clone();
    ev.done = job.progress_done;
    ev.total = job.progress_total;
    ev.unit = job.progress_unit.clone();
    ev.bytes_done = job.bytes_done;
    ev.bytes_total = job.bytes_total;
    ev.rate_bps = job.rate_bps;
    ev.eta_secs = job.eta_secs;
    ev.message = job.message.clone();
    ev.error_code = job.error_code.clone();
    ev.ts_ns = job.updated_at;
    ev
}

fn cmd_jobs_follow(
    jobs_db_path: &Path,
    job_id: &str,
    interval_ms: u64,
    format: OutputFormat,
) -> Result<()> {
    if !jobs_db_path.exists() {
        anyhow::bail!("job ledger does not exist yet: {}", jobs_db_path.display());
    }
    let poll_interval = Duration::from_millis(interval_ms.clamp(50, 10_000));
    let jdb = JobsDatabase::open_read_only(jobs_db_path)?;

    let mut last_updated: Option<i64> = None;
    let mut last_state: Option<JobState> = None;
    let mut seq = 0u64;

    loop {
        let job = jdb
            .get_job(job_id)?
            .ok_or_else(|| anyhow::anyhow!("job not found: {job_id}"))?;

        let changed = last_updated != Some(job.updated_at) || last_state != Some(job.state);
        if changed {
            seq += 1;
            let ev_type = if last_state != Some(job.state) {
                JobEventType::StateChanged
            } else {
                JobEventType::Progress
            };
            match format {
                OutputFormat::Json | OutputFormat::Jsonl => {
                    let ev = job_record_to_event(&job, ev_type, seq);
                    println!("{}", ev.to_json_line().map_err(|e| anyhow::anyhow!("{e}"))?);
                }
                OutputFormat::Text => {
                    println!(
                        "[{}] {} done={}/{} bytes={}{}",
                        job.state.as_str(),
                        job.phase.as_deref().unwrap_or(&job.op_type),
                        job.progress_done,
                        job.progress_total
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "-".into()),
                        human_bytes(job.bytes_done),
                        job.message
                            .as_deref()
                            .map(|m| format!(" — {m}"))
                            .unwrap_or_default()
                    );
                }
            }
            last_updated = Some(job.updated_at);
            last_state = Some(job.state);
        }

        if job.state.is_terminal()
            || matches!(
                job.state,
                JobState::Paused | JobState::Blocked | JobState::Interrupted
            )
        {
            break;
        }
        thread::sleep(poll_interval);
    }
    Ok(())
}

fn cmd_jobs_control(
    jobs_db_path: &Path,
    job_id: &str,
    request: ControlRequest,
    format: OutputFormat,
) -> Result<()> {
    if !jobs_db_path.exists() {
        anyhow::bail!("job ledger does not exist yet: {}", jobs_db_path.display());
    }
    let jdb = JobsDatabase::open_or_create(jobs_db_path)?;
    let pause_reason = if request == ControlRequest::Pause {
        Some(PauseReason::User)
    } else {
        None
    };
    let next_state = jdb.request_control(job_id, request, pause_reason)?;
    let out = JobControlOutput {
        job_id: job_id.to_string(),
        action: request.as_str().to_string(),
        state: next_state,
    };
    emit_control_output(&out, format)
}

fn cmd_jobs_resume(jobs_db_path: &Path, job_id: &str, format: OutputFormat) -> Result<()> {
    if !jobs_db_path.exists() {
        anyhow::bail!("job ledger does not exist yet: {}", jobs_db_path.display());
    }
    let jdb = JobsDatabase::open_or_create(jobs_db_path)?;
    let job = jdb
        .get_job(job_id)?
        .ok_or_else(|| anyhow::anyhow!("job not found: {job_id}"))?;
    if !matches!(job.state, JobState::Paused | JobState::Blocked) {
        anyhow::bail!(
            "cannot resume job '{job_id}' in state '{}' (expected 'paused' or 'blocked')",
            job.state.as_str()
        );
    }
    jdb.transition_state(
        job_id,
        JobState::Queued,
        None,
        Some("re-queued by user resume"),
        None,
    )?;
    let out = JobControlOutput {
        job_id: job_id.to_string(),
        action: "resume".to_string(),
        state: JobState::Queued,
    };
    emit_control_output(&out, format)
}

fn emit_control_output(out: &JobControlOutput, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => print_json(out),
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(out)?);
            Ok(())
        }
        OutputFormat::Text => {
            println!(
                "Job {}: {} -> {}",
                out.job_id,
                out.action,
                out.state.as_str()
            );
            Ok(())
        }
    }
}

fn cmd_jobs_purge(
    cfg: &Config,
    jobs_db_path: &Path,
    older_than_days_opt: Option<u32>,
    keep_opt: Option<usize>,
    dry_run: bool,
    format: OutputFormat,
) -> Result<()> {
    let older_than_days = older_than_days_opt.unwrap_or(cfg.jobs.retention_days);
    let keep_recent = keep_opt.unwrap_or(cfg.jobs.keep_recent);

    if !jobs_db_path.exists() {
        let out = JobPurgeOutput {
            dry_run,
            older_than_days,
            keep_recent,
            purged: 0,
        };
        return emit_purge_output(&out, format);
    }

    let cutoff_ns = (Utc::now() - chrono::Duration::days(i64::from(older_than_days)))
        .timestamp_nanos_opt()
        .unwrap_or(0);

    let purged = if dry_run {
        let jdb = JobsDatabase::open_read_only(jobs_db_path)?;
        let finished = jdb.list_jobs(&JobFilter {
            catalog_path: None,
            states: vec![JobState::Completed, JobState::Cancelled],
            limit: None,
        })?;
        // Count finished jobs that would be eligible after retaining `keep_recent` most recently finished.
        let mut by_finished: Vec<&JobRecord> = finished
            .iter()
            .filter(|j| j.finished_at.is_some())
            .collect();
        by_finished.sort_by(|a, b| {
            b.finished_at
                .cmp(&a.finished_at)
                .then_with(|| b.job_id.cmp(&a.job_id))
        });
        by_finished
            .into_iter()
            .skip(keep_recent)
            .filter(|j| j.finished_at.is_some_and(|ts| ts < cutoff_ns))
            .count() as u64
    } else {
        let jdb = JobsDatabase::open_or_create(jobs_db_path)?;
        jdb.purge_finished_jobs(cutoff_ns, keep_recent)?
    };

    let out = JobPurgeOutput {
        dry_run,
        older_than_days,
        keep_recent,
        purged,
    };
    emit_purge_output(&out, format)
}

fn emit_purge_output(out: &JobPurgeOutput, format: OutputFormat) -> Result<()> {
    match format {
        OutputFormat::Json => print_json(out),
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(out)?);
            Ok(())
        }
        OutputFormat::Text => {
            if out.dry_run {
                println!(
                    "[dry-run] Would purge {} finished job(s) older than {} day(s) (keeping recent {}).",
                    out.purged, out.older_than_days, out.keep_recent
                );
            } else {
                println!(
                    "Purged {} finished job(s) older than {} day(s) (kept recent {}).",
                    out.purged, out.older_than_days, out.keep_recent
                );
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
