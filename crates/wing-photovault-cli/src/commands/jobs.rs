mod resume_interrupted;
mod runner;
pub(crate) use resume_interrupted::run_resume_interrupted;
#[cfg(not(test))]
pub(crate) use resume_interrupted::spawn_standalone_dispatcher;
pub(crate) use runner::{
    JobDispatcher, JobRunReport, QueuedJobArgs, QUEUED_JOB_ARGS_SCHEMA_VERSION,
};

use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;
use wing_photovault_core::config::Config;
use wing_photovault_core::ipc::IpcEndpoint;
use wing_photovault_core::progress::{JobEvent, JobEventType};
use wing_photovault_core::safety_lock::SafetyLockDir;
use wing_photovault_db::{
    ControlRequest, Database, IdentityMatchState, JobAttempt, JobFilter, JobRecord, JobState,
    JobsDatabase, PauseReason, ResourceKind,
};

use crate::cli::{JobsArgs, JobsSubcommand, OutputFormat};
use crate::common::{human_bytes, print_json, print_json_lines};
use crate::storage_guard::{ensure_storage_online, verify_storage_volume};

/// Resolve the `jobs.db` path from `[jobs].db_path` or adjacent to `[general].db_path`.
pub(crate) fn resolve_jobs_db_path(cfg: &Config) -> PathBuf {
    cfg.jobs
        .db_path
        .clone()
        .unwrap_or_else(|| JobsDatabase::default_path_for_catalog(&cfg.general.db_path))
}

/// Normalize catalog path string consistently for `jobs.catalog_path` matching.
///
/// Mirrors `SafetyLockDir::for_catalog_db`: resolves existing paths (including symlinks) via
/// `canonicalize`, and when the file does not exist yet canonicalizes its parent directory and
/// appends the file name so paths stay consistent before and after DB creation.
pub(crate) fn canonical_catalog_path_string(catalog_db_path: &Path) -> String {
    match std::fs::canonicalize(catalog_db_path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => {
            if let Some(file_name) = catalog_db_path.file_name().filter(|s| !s.is_empty()) {
                let parent = catalog_db_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let normalized_parent =
                    std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                normalized_parent
                    .join(file_name)
                    .to_string_lossy()
                    .into_owned()
            } else {
                catalog_db_path.to_string_lossy().into_owned()
            }
        }
    }
}

fn require_non_empty_job_id(job_id: &str) -> Result<()> {
    if job_id.trim().is_empty() {
        anyhow::bail!("job_id must not be empty");
    }
    Ok(())
}

fn parse_state_filters(raw_states: &[String]) -> Result<Vec<JobState>> {
    let mut states = Vec::new();
    for raw in raw_states {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            states.push(JobState::parse(part)?);
        }
    }
    Ok(states)
}

fn compute_purge_cutoff_ns(now: DateTime<Utc>, older_than_days: u32) -> Result<i64> {
    let delta = TimeDelta::try_days(i64::from(older_than_days)).ok_or_else(|| {
        anyhow::anyhow!(
            "older-than-days / retention_days value {older_than_days} overflows timestamp duration"
        )
    })?;
    let cutoff = now.checked_sub_signed(delta).ok_or_else(|| {
        anyhow::anyhow!(
            "older-than-days / retention_days value {older_than_days} is out of datetime range"
        )
    })?;
    cutoff.timestamp_nanos_opt().ok_or_else(|| {
        anyhow::anyhow!(
            "older-than-days / retention_days value {older_than_days} is out of int64 nanosecond timestamp range"
        )
    })
}

/// Verify that `job` belongs to the current config's catalog and host, and enforce
/// ADR 0013 §3 catalog identity & pending-journal checks before allowing resume (or
/// catalog-id consistency on pause/cancel when the catalog is present).
pub(crate) fn verify_job_scope_and_catalog(
    cfg: &Config,
    job: &JobRecord,
    require_resume_checks: bool,
) -> Result<()> {
    let expected_catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    if job.catalog_path != expected_catalog_path {
        anyhow::bail!(
            "refusing to control job '{}': belongs to catalog '{}', not current catalog '{}'",
            job.job_id,
            job.catalog_path,
            expected_catalog_path
        );
    }
    if job.host_id != cfg.host.id {
        anyhow::bail!(
            "refusing to control job '{}': belongs to host '{}', not current host '{}'",
            job.job_id,
            job.host_id,
            cfg.host.id
        );
    }

    if require_resume_checks {
        if !cfg.general.db_path.exists() {
            anyhow::bail!(
                "refusing to resume job '{}': catalog database does not exist at '{}'",
                job.job_id,
                cfg.general.db_path.display()
            );
        }
        let cat_db = Database::open_read_only(&cfg.general.db_path).with_context(|| {
            format!(
                "refusing to resume job '{}': failed to open catalog '{}'",
                job.job_id,
                cfg.general.db_path.display()
            )
        })?;
        let Some(expected_id) = job
            .catalog_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            anyhow::bail!(
                "refusing to resume job '{}': job has no recorded catalog_id to verify catalog identity",
                job.job_id
            );
        };
        let actual_id = cat_db.catalog_id()?;
        let Some(actual_id) = actual_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            anyhow::bail!(
                "refusing to resume job '{}': catalog '{}' has no recorded catalog_id",
                job.job_id,
                cfg.general.db_path.display()
            );
        };
        if actual_id != expected_id {
            anyhow::bail!(
                "refusing to resume job '{}': catalog_id mismatch (job expects '{expected_id}', catalog has '{actual_id}')",
                job.job_id
            );
        }
        if let Some(op_group_id) = job.op_group_id.as_deref() {
            let pending = cat_db.count_pending_journal_for_group(op_group_id)?;
            if pending > 0 {
                anyhow::bail!(
                    "refusing to resume job '{}': {pending} pending journal entry(ies) remain for op_group_id '{op_group_id}'; run `wingpv journal --recover` first",
                    job.job_id
                );
            }
        }
        verify_job_storage_resources_for_resume(cfg, &cat_db, job)?;
    } else if let Some(expected_id) = job.catalog_id.as_deref() {
        if cfg.general.db_path.exists() {
            let cat_db = Database::open_read_only(&cfg.general.db_path).with_context(|| {
                format!(
                    "refusing to control job '{}': failed to open catalog '{}' to verify catalog_id",
                    job.job_id,
                    cfg.general.db_path.display()
                )
            })?;
            let actual_id = cat_db.catalog_id()?;
            if actual_id.as_deref() != Some(expected_id) {
                anyhow::bail!(
                    "refusing to control job '{}': catalog_id mismatch (job expects '{expected_id}', catalog has {:?})",
                    job.job_id,
                    actual_id
                );
            }
        }
    }

    Ok(())
}

/// Verify a single storage against current config, online state, `.wing-volume-id` identity
/// (config -> DB), and read-only `mount_probe` assessment.
pub(crate) fn verify_single_storage_for_resume(
    cfg: &Config,
    cat_db: &Database,
    storage_id: &str,
    context_label: &str,
) -> Result<()> {
    let st = cfg
        .storages
        .iter()
        .find(|s| s.id == storage_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "refusing {context_label}: storage '{storage_id}' is missing from config"
            )
        })?;
    ensure_storage_online(st, context_label)?;
    verify_storage_volume(cat_db, st, context_label)?;

    let assessment = cat_db
        .probe_mount_live(&st.id, &cfg.host.id, true)
        .with_context(|| {
            format!(
                "refusing {context_label}: failed mount_probe for storage '{}' on host '{}'",
                st.id, cfg.host.id
            )
        })?;
    if assessment.storage.retired {
        anyhow::bail!(
            "refusing {context_label}: storage '{}' is marked retired",
            st.id
        );
    }
    if assessment.root_path.as_deref() != Some(st.root.as_path()) {
        anyhow::bail!(
            "refusing {context_label}: storage '{}' mount root mismatch (config '{}', DB {:?})",
            st.id,
            st.root.display(),
            assessment.root_path
        );
    }
    match assessment.match_state {
        IdentityMatchState::Verified { .. } | IdentityMatchState::Unregistered { .. } => {}
        other => {
            anyhow::bail!(
                "refusing {context_label}: storage '{}' mount_probe state is {:?} on host '{}'",
                st.id,
                other,
                cfg.host.id
            );
        }
    }
    Ok(())
}

/// Verify every `Storage` resource declared by `job` against current config, online state,
/// `.wing-volume-id` identity (config -> DB), and read-only `mount_probe` assessment.
pub(crate) fn verify_job_storage_resources_for_resume(
    cfg: &Config,
    cat_db: &Database,
    job: &JobRecord,
) -> Result<()> {
    for res in job
        .resources
        .iter()
        .filter(|r| r.kind == ResourceKind::Storage)
    {
        verify_single_storage_for_resume(cfg, cat_db, &res.id, "resume target")
            .with_context(|| format!("refusing to resume job '{}'", job.job_id))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct JobDetailOutput {
    job: JobRecord,
    attempts: Vec<JobAttempt>,
}

/// Serialize and validate a canonical worker argv as `QueuedJobArgs` JSON so foreground
/// executions can be safely paused and resumed via `jobs resume`.
pub(crate) fn build_resumable_args_json(op_type: &str, argv: Vec<String>) -> Option<String> {
    let raw = serde_json::to_string(&QueuedJobArgs {
        schema_version: QUEUED_JOB_ARGS_SCHEMA_VERSION,
        argv,
    })
    .ok()?;
    QueuedJobArgs::parse_and_validate(&raw, op_type).ok()?;
    Some(raw)
}

#[derive(Debug, Clone, Serialize)]
struct JobControlOutput {
    job_id: String,
    action: String,
    state: JobState,
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatch_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct JobPurgeOutput {
    dry_run: bool,
    all_catalogs: bool,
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

    if args.subcommand.is_some()
        && (args.resume_interrupted || args.dry_run || args.no_dispatch)
    {
        anyhow::bail!(
            "--resume-interrupted, --dry-run, and --no-dispatch cannot be combined with a `jobs` subcommand"
        );
    }
    if !args.resume_interrupted && (args.dry_run || args.no_dispatch) {
        anyhow::bail!("--dry-run and --no-dispatch require --resume-interrupted");
    }

    match &args.subcommand {
        None if args.resume_interrupted => {
            let report = resume_interrupted::run_resume_interrupted(
                config_path,
                &cfg,
                &jobs_db_path,
                args.dry_run,
                args.no_dispatch,
            )?;
            resume_interrupted::emit_resume_interrupted_report(&report, format)
        }
        None => cmd_jobs_list(&cfg, &jobs_db_path, args, format),
        Some(JobsSubcommand::Show { job_id }) => cmd_jobs_show(&jobs_db_path, job_id, format),
        Some(JobsSubcommand::Follow {
            job_id,
            interval_ms,
        }) => cmd_jobs_follow(&jobs_db_path, job_id, *interval_ms, format),
        Some(JobsSubcommand::Pause { job_id }) => {
            cmd_jobs_control(&cfg, &jobs_db_path, job_id, ControlRequest::Pause, format)
        }
        Some(JobsSubcommand::Cancel { job_id }) => {
            cmd_jobs_control(&cfg, &jobs_db_path, job_id, ControlRequest::Cancel, format)
        }
        Some(JobsSubcommand::Resume { job_id }) => {
            cmd_jobs_resume(config_path, &cfg, &jobs_db_path, job_id, format)
        }
        Some(JobsSubcommand::Purge {
            older_than_days,
            keep,
            all_catalogs,
            dry_run,
        }) => cmd_jobs_purge(
            &cfg,
            &jobs_db_path,
            *older_than_days,
            *keep,
            *all_catalogs,
            *dry_run,
            format,
        ),
        Some(JobsSubcommand::Run { once, interval_ms }) => {
            runner::cmd_jobs_run(config_path, &cfg, &jobs_db_path, *once, *interval_ms, format)
        }
    }
}

fn cmd_jobs_list(
    cfg: &Config,
    jobs_db_path: &Path,
    args: &JobsArgs,
    format: OutputFormat,
) -> Result<()> {
    // Validate all filter arguments BEFORE touching or mutating jobs.db.
    let mut states = parse_state_filters(&args.state)?;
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

    if !jobs_db_path.exists() {
        return emit_job_list(&[], format);
    }

    let catalog_path_str = canonical_catalog_path_string(&cfg.general.db_path);
    let jdb = if args.detect_interrupted {
        let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let db = JobsDatabase::open_existing(jobs_db_path)?;
        let _ = db.detect_interrupted_jobs(&catalog_path_str, &cfg.host.id, &lock_dir)?;
        db
    } else {
        JobsDatabase::open_read_only(jobs_db_path)?
    };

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
    require_non_empty_job_id(job_id)?;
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
    require_non_empty_job_id(job_id)?;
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
    cfg: &Config,
    jobs_db_path: &Path,
    job_id: &str,
    request: ControlRequest,
    format: OutputFormat,
) -> Result<()> {
    require_non_empty_job_id(job_id)?;
    if !jobs_db_path.exists() {
        anyhow::bail!("job ledger does not exist yet: {}", jobs_db_path.display());
    }
    let jdb = JobsDatabase::open_existing(jobs_db_path)?;
    let job = jdb
        .get_job(job_id)?
        .ok_or_else(|| anyhow::anyhow!("job not found: {job_id}"))?;
    verify_job_scope_and_catalog(cfg, &job, false)?;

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
        dispatch_mode: None,
    };
    emit_control_output(&out, format)
}

fn cmd_jobs_resume(
    config_path: &Path,
    cfg: &Config,
    jobs_db_path: &Path,
    job_id: &str,
    format: OutputFormat,
) -> Result<()> {
    require_non_empty_job_id(job_id)?;
    if !jobs_db_path.exists() {
        anyhow::bail!("job ledger does not exist yet: {}", jobs_db_path.display());
    }
    let jdb = JobsDatabase::open_existing(jobs_db_path)?;
    let job = jdb
        .get_job(job_id)?
        .ok_or_else(|| anyhow::anyhow!("job not found: {job_id}"))?;
    verify_job_scope_and_catalog(cfg, &job, true)?;

    if !matches!(job.state, JobState::Paused | JobState::Blocked) {
        anyhow::bail!(
            "cannot resume job '{job_id}' in state '{}' (expected 'paused' or 'blocked')",
            job.state.as_str()
        );
    }
    let parsed = QueuedJobArgs::parse_and_validate(&job.args_json, &job.op_type).with_context(
        || {
            format!(
                "cannot resume job '{job_id}': job was not recorded with resumable worker arguments; re-run the command directly"
            )
        },
    )?;
    jdb.transition_state(
        job_id,
        JobState::Queued,
        None,
        Some("re-queued by user resume"),
        None,
    )?;

    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let endpoint = IpcEndpoint::for_catalog_path(&catalog_path);
    let dispatch_mode = if super::background::try_wake_daemon(&endpoint) {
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
            if let Err(err) =
                super::background::spawn_detached_worker(config_path, job_id, &parsed.argv)
            {
                if let Ok(expected_no) = jdb.latest_attempt_no(job_id) {
                    let _ = jdb.block_queued_job_if_unchanged(
                        job_id,
                        expected_no,
                        &err.to_string(),
                        Some("WORKER_SPAWN_FAILED"),
                    );
                }
                return Err(err);
            }
            "standalone_worker".to_string()
        }
        #[cfg(test)]
        {
            let _ = (config_path, &parsed.argv);
            "queued".to_string()
        }
    };

    let out = JobControlOutput {
        job_id: job_id.to_string(),
        action: "resume".to_string(),
        state: JobState::Queued,
        dispatch_mode: Some(dispatch_mode),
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
    all_catalogs: bool,
    dry_run: bool,
    format: OutputFormat,
) -> Result<()> {
    let older_than_days = older_than_days_opt.unwrap_or(cfg.jobs.retention_days);
    let keep_recent = keep_opt.unwrap_or(cfg.jobs.keep_recent);

    // When `older_than_days` is omitted and config sets `retention_days = 0`, keep indefinitely.
    if older_than_days_opt.is_none() && older_than_days == 0 {
        let out = JobPurgeOutput {
            dry_run,
            all_catalogs,
            older_than_days,
            keep_recent,
            purged: 0,
        };
        return emit_purge_output(&out, format);
    }

    // Validate timestamp bounds BEFORE opening or mutating jobs.db.
    let cutoff_ns = compute_purge_cutoff_ns(Utc::now(), older_than_days)?;

    if !jobs_db_path.exists() {
        let out = JobPurgeOutput {
            dry_run,
            all_catalogs,
            older_than_days,
            keep_recent,
            purged: 0,
        };
        return emit_purge_output(&out, format);
    }

    let scope = if all_catalogs {
        None
    } else {
        Some(canonical_catalog_path_string(&cfg.general.db_path))
    };

    let purged = if dry_run {
        let jdb = JobsDatabase::open_read_only(jobs_db_path)?;
        jdb.count_purgeable_finished_jobs(scope.as_deref(), cutoff_ns, keep_recent)?
    } else {
        let jdb = JobsDatabase::open_existing(jobs_db_path)?;
        jdb.purge_finished_jobs(scope.as_deref(), cutoff_ns, keep_recent)?
    };

    let out = JobPurgeOutput {
        dry_run,
        all_catalogs,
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
            let scope_label = if out.all_catalogs {
                "all catalogs"
            } else {
                "current catalog"
            };
            if out.dry_run {
                println!(
                    "[dry-run] Would purge {} finished job(s) ({scope_label}) older than {} day(s) (keeping recent {}).",
                    out.purged, out.older_than_days, out.keep_recent
                );
            } else {
                println!(
                    "Purged {} finished job(s) ({scope_label}) older than {} day(s) (kept recent {}).",
                    out.purged, out.older_than_days, out.keep_recent
                );
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;
