//! Shared foreground job session helper integrating `JobsDatabase` and `SafetyLockDir`.
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §3–§4.1.
//!
//! - Acquires canonical OS Safety Locks (`Catalog` -> `Storage(id asc)`) **before** opening or
//!   writing `jobs.db`, so lock contention fails closed without leaving orphan `queued` rows.
//! - Acquires the per-attempt OS lock via `JobsDatabase::start_attempt` before committing
//!   `running`.
//! - Throttles progress updates (>= 1s) and cooperative `control_request` polls (>= 250ms) so
//!   high-throughput loops avoid unnecessary SQLite write/read overhead.
//! - Provides a `Drop` safety net so early `?` returns never leave phantom `running` rows.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::warn;
use wing_photovault_core::config::Config;
use wing_photovault_core::platform::{evaluate_ac_power_gate, PowerSourceState};
use wing_photovault_core::safety_lock::{LockMode, LockRequest, SafetyLockDir, SafetyLockGuard};
use wing_photovault_db::{
    ControlRequest, Database, JobAttempt, JobPriority, JobProgressUpdate, JobResourceSpec,
    JobState, JobsDatabase, NewJobInput, PauseReason, ResourceKind, ResumePolicy,
};

use crate::commands::jobs::{
    canonical_catalog_path_string, resolve_jobs_db_path, verify_job_storage_resources_for_resume,
    QueuedJobArgs,
};
use crate::common::catalog;

#[derive(Debug, Clone)]
struct AdoptedJobContext {
    job_id: String,
    invoked_argv: Option<Vec<String>>,
}

thread_local! {
    static ADOPTED_JOB: RefCell<Option<AdoptedJobContext>> = const { RefCell::new(None) };
}

static MINI_UI_EMIT_JOB_ID: AtomicBool = AtomicBool::new(false);

/// Enable or disable emitting `WINGPV_MINI_UI_JOB_ID=<job_id>` on stderr when a `JobSession` starts.
/// Activated exclusively by `--mini-ui-protocol=2` so normal CLI output stays untouched.
pub(crate) fn set_mini_ui_emit_job_id(enabled: bool) {
    MINI_UI_EMIT_JOB_ID.store(enabled, Ordering::Relaxed);
}

/// Register a `job_id` (and optional invoked worker argv) passed via `--job-id` for the next
/// [`JobSession::start`] call on this thread.
pub(crate) fn set_adopted_job(job_id: String, invoked_argv: Option<Vec<String>>) {
    ADOPTED_JOB.with(|slot| {
        *slot.borrow_mut() = Some(AdoptedJobContext {
            job_id,
            invoked_argv,
        });
    });
}

#[cfg(test)]
pub(crate) fn clear_adopted_job() {
    ADOPTED_JOB.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

pub(crate) fn has_adopted_job() -> bool {
    ADOPTED_JOB.with(|slot| slot.borrow().is_some())
}

/// Consume the thread-local adopted job context and reject execution before opening any writable
/// catalog connection. If the job in `jobs.db` is still `Queued` in this `(catalog_path, host_id)`
/// scope (and matches `invoked_argv` when present), conditionally transitions it to `Blocked`
/// with `error_code` so the dispatcher does not respawn it indefinitely.
pub(crate) fn reject_adopted_job(cfg: &Config, reason: &str, error_code: &str) -> Result<()> {
    let Some(ctx) = take_adopted_job() else {
        return Ok(());
    };
    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let jobs_db_path = resolve_jobs_db_path(cfg);
    if let Ok(jobs_db) = JobsDatabase::open_existing(&jobs_db_path) {
        if let Ok(Some(existing)) = jobs_db.get_job(&ctx.job_id) {
            let scope_matches = existing.state == JobState::Queued
                && existing.catalog_path == catalog_path
                && existing.host_id == cfg.host.id;
            let argv_matches = match ctx.invoked_argv.as_ref() {
                Some(actual_argv) => {
                    QueuedJobArgs::parse_and_validate(&existing.args_json, &existing.op_type)
                        .is_ok_and(|parsed| &parsed.argv == actual_argv)
                }
                None => true,
            };
            if scope_matches && argv_matches {
                if let Ok(expected_no) = jobs_db.latest_attempt_no(&ctx.job_id) {
                    let _ = jobs_db.block_queued_job_if_unchanged(
                        &ctx.job_id,
                        expected_no,
                        reason,
                        Some(error_code),
                    );
                }
            }
        }
    }
    anyhow::bail!("{reason}");
}

/// If a `--job-id` worker fails before calling `JobSession::start`, transition the matching
/// `Queued` row to `Blocked` (`PRE_ADOPTION_FAILED`) so it is not left orphaned in the queue.
pub(crate) fn block_unadopted_job_on_error(config_path: &std::path::Path, err: &anyhow::Error) {
    if !has_adopted_job() {
        return;
    }
    let Ok(cfg) = Config::load(config_path) else {
        let _ = take_adopted_job();
        return;
    };
    let _ = reject_adopted_job(&cfg, &err.to_string(), "PRE_ADOPTION_FAILED");
}

fn take_adopted_job() -> Option<AdoptedJobContext> {
    ADOPTED_JOB.with(|slot| slot.borrow_mut().take())
}

fn lock_mode_covers(declared: LockMode, required: LockMode) -> bool {
    declared == LockMode::Exclusive || required == LockMode::Shared
}

const PROGRESS_THROTTLE: Duration = Duration::from_secs(1);
const CONTROL_POLL_THROTTLE: Duration = Duration::from_millis(250);

/// Configuration for starting a foreground [`JobSession`].
#[derive(Debug, Clone)]
pub(crate) struct JobSessionSpec {
    pub(crate) op_type: String,
    pub(crate) op_group_id: Option<String>,
    pub(crate) args_json: String,
    pub(crate) priority: JobPriority,
    pub(crate) resume_policy: ResumePolicy,
    pub(crate) catalog_lock: LockMode,
    pub(crate) initial_storage_locks: Vec<(String, LockMode)>,
    pub(crate) declared_resources: Vec<JobResourceSpec>,
    pub(crate) progress_unit: String,
}

impl JobSessionSpec {
    /// Build a `job_resources` declaration list containing `Catalog` plus the given storages.
    pub(crate) fn declare_resources(
        catalog_lock: LockMode,
        storages: impl IntoIterator<Item = (String, LockMode)>,
    ) -> Vec<JobResourceSpec> {
        let mut resources = vec![JobResourceSpec {
            kind: ResourceKind::Catalog,
            id: "catalog".to_string(),
            mode: catalog_lock,
        }];
        for (id, mode) in storages {
            resources.push(JobResourceSpec {
                kind: ResourceKind::Storage,
                id,
                mode,
            });
        }
        resources
    }
}

/// Active foreground job ledger entry and held OS Safety Locks.
pub(crate) struct JobSession {
    jobs_db: JobsDatabase,
    lock_dir: SafetyLockDir,
    job_id: String,
    op_group_id: Option<String>,
    attempt: JobAttempt,
    _resource_guard: SafetyLockGuard,
    _attempt_guard: SafetyLockGuard,
    progress_unit: String,
    started_at: Instant,
    last_progress_at: Option<Instant>,
    pending_progress: Option<JobProgressUpdate>,
    last_control_poll: Option<Instant>,
    finished: bool,
}

impl JobSession {
    /// Acquire initial Safety Locks **before** opening a writable catalog connection
    /// (via `catalog::open_and_register_host`), record a new job in `jobs.db`, and start its
    /// first attempt.
    ///
    /// Returns an error without opening/writing the catalog or creating a `jobs.db` row if any
    /// requested lock is busy.
    pub(crate) fn start(cfg: &Config, spec: JobSessionSpec) -> Result<(Self, Database)> {
        Self::start_with_db_opener(cfg, spec, catalog::open_and_register_host)
    }

    /// Variant of [`Self::start`] allowing callers (e.g., `archive-evict`) to supply their own
    /// database opener while preserving the strict lock-before-DB-open invariant.
    pub(crate) fn start_with_db_opener<F>(
        cfg: &Config,
        spec: JobSessionSpec,
        open_db: F,
    ) -> Result<(Self, Database)>
    where
        F: FnOnce(&Config) -> Result<Database>,
    {
        let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path).with_context(|| {
            format!(
                "failed to resolve safety lock directory for catalog '{}'",
                cfg.general.db_path.display()
            )
        })?;

        // When `.locks/` does not exist yet and the catalog DB file already exists, validate the
        // catalog immutably before creating `.locks/` so corrupt or unsupported-schema DBs fail
        // closed with zero filesystem side effects (D12 invariant). When `.locks/` already exists
        // (e.g. a concurrent `db restore` holds `Catalog(Exclusive)`), acquire the lock first
        // without touching the DB file.
        if !lock_dir.path().exists() && cfg.general.db_path.exists() {
            drop(Database::open_preview(&cfg.general.db_path).with_context(|| {
                format!(
                    "failed to validate catalog database '{}'",
                    cfg.general.db_path.display()
                )
            })?);
        }

        let mut lock_req = LockRequest::new().with_catalog(spec.catalog_lock);
        for (storage_id, mode) in &spec.initial_storage_locks {
            lock_req.add_storage(storage_id.clone(), *mode);
        }

        // Fail Closed before opening writable catalog DB or touching jobs.db so LockBusy never
        // writes hosts/WAL sidecars or leaves an orphan queued row.
        let resource_guard = lock_dir.try_acquire(&lock_req).with_context(|| {
            format!(
                "refusing to start '{}': required safety lock is busy",
                spec.op_type
            )
        })?;

        let adopted_ctx = take_adopted_job();
        let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
        let jobs_db_path = resolve_jobs_db_path(cfg);

        // If adopting an existing `Queued` job, validate BOTH `jobs.db` and the read-only catalog
        // **before** opening a writable catalog connection so rejected adoptions never register
        // hosts or mutate `catalog_meta`.
        let (jobs_db, job_id, effective_op_group_id, attempt, attempt_guard, catalog_db) =
            if let Some(ctx) = adopted_ctx {
                let adopt_id = ctx.job_id;
                let jobs_db = JobsDatabase::open_existing(&jobs_db_path).with_context(|| {
                    format!(
                        "refusing to adopt job '{adopt_id}': job ledger database '{}' does not exist",
                        jobs_db_path.display()
                    )
                })?;
                let existing = jobs_db.get_job(&adopt_id)?.ok_or_else(|| {
                    anyhow::anyhow!("refusing to adopt unknown job '{adopt_id}'")
                })?;
                if existing.state != JobState::Queued {
                    anyhow::bail!(
                        "refusing to adopt job '{adopt_id}': expected state 'queued', got '{}'",
                        existing.state.as_str()
                    );
                }
                if existing.catalog_path != catalog_path {
                    anyhow::bail!(
                        "refusing to adopt job '{adopt_id}': belongs to catalog '{}', not '{catalog_path}'",
                        existing.catalog_path
                    );
                }
                if existing.host_id != cfg.host.id {
                    anyhow::bail!(
                        "refusing to adopt job '{adopt_id}': belongs to host '{}', not '{}'",
                        existing.host_id,
                        cfg.host.id
                    );
                }
                if existing.op_type != spec.op_type {
                    anyhow::bail!(
                        "refusing to adopt job '{adopt_id}': op_type mismatch (job '{}', worker '{}')",
                        existing.op_type,
                        spec.op_type
                    );
                }
                let parsed_args =
                    QueuedJobArgs::parse_and_validate(&existing.args_json, &existing.op_type)
                        .with_context(|| {
                            format!(
                                "refusing to adopt job '{adopt_id}': persisted args_json is not a valid QueuedJobArgs"
                            )
                        })?;
                if let Some(ref actual_argv) = ctx.invoked_argv {
                    if actual_argv != &parsed_args.argv {
                        anyhow::bail!(
                            "refusing to adopt job '{adopt_id}': invoked argv {:?} does not match persisted argv {:?}",
                            actual_argv,
                            parsed_args.argv
                        );
                    }
                }
                let expected_attempt_no = jobs_db.latest_attempt_no(&adopt_id)?;

                // Require every static Catalog and Storage resource needed by the worker to be
                // explicitly declared in `job_resources` with sufficient lock strength (even when
                // the persisted job declared 0 storages).
                let mut declared_modes: std::collections::HashMap<(ResourceKind, &str), LockMode> =
                    std::collections::HashMap::new();
                for res in &existing.resources {
                    if matches!(res.kind, ResourceKind::Catalog | ResourceKind::Storage) {
                        declared_modes
                            .entry((res.kind, res.id.as_str()))
                            .and_modify(|m| {
                                if res.mode == LockMode::Exclusive {
                                    *m = LockMode::Exclusive;
                                }
                            })
                            .or_insert(res.mode);
                    }
                }
                for req in spec
                    .declared_resources
                    .iter()
                    .filter(|r| matches!(r.kind, ResourceKind::Catalog | ResourceKind::Storage))
                {
                    let res_check = match declared_modes.get(&(req.kind, req.id.as_str())).copied()
                    {
                        None => Err(format!(
                            "refusing to adopt job '{adopt_id}': required {} resource '{}' ({}) is not declared in job_resources",
                            req.kind.as_str(),
                            req.id,
                            req.mode.as_str()
                        )),
                        Some(declared_mode) if !lock_mode_covers(declared_mode, req.mode) => Err(
                            format!(
                                "refusing to adopt job '{adopt_id}': declared {} resource '{}' has mode '{}', weaker than required '{}'",
                                req.kind.as_str(),
                                req.id,
                                declared_mode.as_str(),
                                req.mode.as_str()
                            ),
                        ),
                        Some(_) => Ok(()),
                    };
                    if let Err(msg) = res_check {
                        if ctx.invoked_argv.is_some() {
                            let _ = jobs_db.block_queued_job_if_unchanged(
                                &adopt_id,
                                expected_attempt_no,
                                &msg,
                                Some("INVALID_RESOURCES"),
                            );
                        }
                        anyhow::bail!("{msg}");
                    }
                }

                let precheck = (|| -> Result<()> {
                    let cat_ro = Database::open_read_only(&cfg.general.db_path)?;
                    let Some(expected_cat_id) = existing
                        .catalog_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        anyhow::bail!(
                            "job '{adopt_id}' has no recorded catalog_id to verify catalog identity"
                        );
                    };
                    let actual_cat_id = cat_ro.catalog_id()?;
                    if actual_cat_id.as_deref() != Some(expected_cat_id) {
                        anyhow::bail!(
                            "catalog_id mismatch (job expects '{expected_cat_id}', catalog has {actual_cat_id:?})"
                        );
                    }
                    if let Some(op_group_id) = existing.op_group_id.as_deref() {
                        let pending = cat_ro.count_pending_journal_for_group(op_group_id)?;
                        if pending > 0 {
                            anyhow::bail!(
                                "{pending} pending journal entry(ies) remain for op_group_id '{op_group_id}'"
                            );
                        }
                    }
                    verify_job_storage_resources_for_resume(cfg, &cat_ro, &existing)?;
                    Ok(())
                })();
                if let Err(err) = precheck {
                    let msg = format!("worker pre-check failed: {err}");
                    let _ = jobs_db.block_queued_job_if_unchanged(
                        &adopt_id,
                        expected_attempt_no,
                        &msg,
                        Some("PRECHECK_FAILED"),
                    );
                    return Err(err);
                }

                // All read-only adoption checks passed; open writable catalog DB now.
                let catalog_db = open_db(cfg)?;
                let (attempt, attempt_guard, effective_op_group_id) = jobs_db
                    .adopt_queued_attempt(
                        &adopt_id,
                        expected_attempt_no,
                        std::process::id(),
                        &lock_dir,
                        spec.op_group_id.as_deref(),
                        &spec.declared_resources,
                    )
                    .with_context(|| format!("failed to atomically adopt job '{adopt_id}'"))?;
                (
                    jobs_db,
                    adopt_id,
                    effective_op_group_id,
                    attempt,
                    attempt_guard,
                    catalog_db,
                )
            } else {
                let catalog_db = open_db(cfg)?;
                let catalog_id = catalog_db
                    .ensure_catalog_id()
                    .context("failed to read or initialize catalog_id")?;
                let jobs_db = JobsDatabase::open_or_create(&jobs_db_path).with_context(|| {
                    format!(
                        "failed to open job ledger database '{}'",
                        jobs_db_path.display()
                    )
                })?;
                let effective_op_group_id = spec.op_group_id.clone();
                let job = jobs_db
                    .create_job(&NewJobInput {
                        catalog_path,
                        catalog_id: Some(catalog_id),
                        host_id: cfg.host.id.clone(),
                        op_type: spec.op_type,
                        op_group_id: spec.op_group_id,
                        args_json: spec.args_json,
                        priority: spec.priority,
                        resume_policy: spec.resume_policy,
                        resources: spec.declared_resources,
                    })
                    .context("failed to create job record in jobs.db")?;
                let (attempt, attempt_guard) = jobs_db
                    .start_attempt(&job.job_id, std::process::id(), &lock_dir)
                    .with_context(|| format!("failed to start attempt for job '{}'", job.job_id))?;
                (
                    jobs_db,
                    job.job_id,
                    effective_op_group_id,
                    attempt,
                    attempt_guard,
                    catalog_db,
                )
            };

        if MINI_UI_EMIT_JOB_ID.load(Ordering::Relaxed) {
            eprintln!("WINGPV_MINI_UI_JOB_ID={job_id}");
        }

        Ok((
            Self {
                jobs_db,
                lock_dir,
                job_id,
                op_group_id: effective_op_group_id,
                attempt,
                _resource_guard: resource_guard,
                _attempt_guard: attempt_guard,
                progress_unit: spec.progress_unit,
                started_at: Instant::now(),
                last_progress_at: None,
                pending_progress: None,
                last_control_poll: None,
                finished: false,
            },
            catalog_db,
        ))
    }

    #[cfg(test)]
    pub(crate) fn job_id(&self) -> &str {
        &self.job_id
    }

    pub(crate) fn op_group_id(&self) -> Option<&str> {
        self.op_group_id.as_deref()
    }

    /// Persist additional dynamically acquired resource declarations in `job_resources`.
    pub(crate) fn record_resources(&self, resources: &[JobResourceSpec]) -> Result<()> {
        self.jobs_db
            .add_job_resources(&self.job_id, resources)
            .with_context(|| {
                format!(
                    "failed to persist dynamic job resources for job '{}'",
                    self.job_id
                )
            })
    }

    /// Acquire a single storage lock dynamically (e.g., per-storage loops in `scan`/`verify`
    /// or discovered source storages in `backup`).
    pub(crate) fn acquire_storage_lock(
        &self,
        storage_id: &str,
        mode: LockMode,
    ) -> Result<SafetyLockGuard> {
        self.lock_dir
            .try_acquire(&LockRequest::new().with_storage(storage_id, mode))
            .with_context(|| {
                format!(
                    "refusing to access storage '{storage_id}' ({}): safety lock is busy",
                    mode.as_str()
                )
            })
    }

    /// Report progress if at least [`PROGRESS_THROTTLE`] has elapsed since the previous update.
    ///
    /// When throttled, retains the latest update so it can be flushed once at job finish.
    pub(crate) fn report_progress(&mut self, update: JobProgressUpdate) {
        if let Some(last) = self.last_progress_at {
            if last.elapsed() < PROGRESS_THROTTLE {
                self.pending_progress = Some(update);
                return;
            }
        }
        self.force_report_progress(update);
    }

    /// Report progress immediately, bypassing throttling.
    pub(crate) fn force_report_progress(&mut self, mut update: JobProgressUpdate) {
        self.pending_progress = None;
        if update.progress_unit.is_none() && !self.progress_unit.is_empty() {
            update.progress_unit = Some(self.progress_unit.clone());
        }
        if update.rate_bps.is_none() && update.bytes_done > 0 {
            update.rate_bps = self.elapsed_rate_bps(update.bytes_done);
        }
        self.last_progress_at = Some(Instant::now());
        if let Err(err) = self
            .jobs_db
            .update_progress(&self.job_id, &self.attempt.attempt_id, &update)
        {
            warn!(
                job_id = %self.job_id,
                error = %err,
                "failed to update job progress in jobs.db"
            );
        }
    }

    /// Poll `control_request` if at least [`CONTROL_POLL_THROTTLE`] has elapsed since the last poll.
    pub(crate) fn poll_control(&mut self) -> ControlRequest {
        if let Some(last) = self.last_control_poll {
            if last.elapsed() < CONTROL_POLL_THROTTLE {
                return ControlRequest::None;
            }
        }
        self.poll_control_now()
    }

    /// Poll `control_request` immediately, bypassing throttling.
    pub(crate) fn poll_control_now(&mut self) -> ControlRequest {
        self.last_control_poll = Some(Instant::now());
        match self.jobs_db.read_control_request(&self.job_id) {
            Ok(req) => req,
            Err(err) => {
                warn!(
                    job_id = %self.job_id,
                    error = %err,
                    "failed to read control_request from jobs.db"
                );
                ControlRequest::None
            }
        }
    }

    /// Finish the job as `Completed` (atomically resolving to `Cancelled` if a cancel request
    /// raced with completion). Returns the committed final state, or `None` if finalization failed.
    pub(crate) fn finish_completed(mut self, message: Option<&str>) -> Option<JobState> {
        self.finish_inner(JobState::Completed, None, Some(0), message, None)
    }

    /// Finish the job as `Paused`, preserving the recorded `pause_reason` (default `User`) and
    /// atomically resolving to `Cancelled` if a cancel request arrived after polling `Pause`.
    /// Returns the committed final state, or `None` if finalization failed.
    pub(crate) fn finish_paused(mut self, message: Option<&str>) -> Option<JobState> {
        self.finish_inner(JobState::Paused, None, Some(0), message, None)
    }

    /// Finish the job as `Cancelled`. Returns the committed final state, or `None` if failed.
    pub(crate) fn finish_cancelled(mut self, message: Option<&str>) -> Option<JobState> {
        self.finish_inner(JobState::Cancelled, None, Some(0), message, None)
    }

    /// Finish the job as `Blocked` (e.g., lock contention or missing prerequisite).
    /// Returns the committed final state, or `None` if finalization failed.
    pub(crate) fn finish_blocked(
        mut self,
        message: Option<&str>,
        error_code: Option<&str>,
    ) -> Option<JobState> {
        self.finish_inner(JobState::Blocked, None, Some(1), message, error_code)
    }

    /// Finish the job as `Failed`. Returns the committed final state, or `None` if failed.
    pub(crate) fn finish_failed(
        mut self,
        message: Option<&str>,
        error_code: Option<&str>,
    ) -> Option<JobState> {
        self.finish_inner(JobState::Failed, None, Some(1), message, error_code)
    }

    /// Dispatch a cooperative stop control request to the corresponding terminal/paused transition.
    /// Returns the committed final state, or `None` if finalization failed.
    pub(crate) fn finish_control(
        self,
        ctrl: ControlRequest,
        message: Option<&str>,
    ) -> Option<JobState> {
        match ctrl {
            ControlRequest::Pause => self.finish_paused(message),
            ControlRequest::Cancel => self.finish_cancelled(message),
            ControlRequest::None => self.finish_completed(message),
        }
    }

    fn elapsed_rate_bps(&self, bytes_done: u64) -> Option<u64> {
        let secs = self.started_at.elapsed().as_secs_f64();
        if secs > 0.05 {
            Some((bytes_done as f64 / secs) as u64)
        } else {
            None
        }
    }

    fn finish_inner(
        &mut self,
        next_state: JobState,
        pause_reason: Option<PauseReason>,
        exit_code: Option<i32>,
        message: Option<&str>,
        error_code: Option<&str>,
    ) -> Option<JobState> {
        if self.finished {
            return None;
        }
        if let Some(pending) = self.pending_progress.take() {
            self.force_report_progress(pending);
        }
        match self.jobs_db.finish_attempt_resolving_control(
            &self.job_id,
            &self.attempt.attempt_id,
            next_state,
            pause_reason,
            exit_code,
            message,
            error_code,
        ) {
            Ok(effective_state) => {
                self.finished = true;
                Some(effective_state)
            }
            Err(err) => {
                warn!(
                    job_id = %self.job_id,
                    next_state = next_state.as_str(),
                    error = %err,
                    "failed to finalize job state in jobs.db"
                );
                None
            }
        }
    }
}

impl Drop for JobSession {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let job_opt = self.jobs_db.get_job(&self.job_id).ok().flatten();
        match job_opt.map(|j| (j.state, j.pause_reason)) {
            Some((JobState::Pausing, reason)) => {
                self.finish_inner(
                    JobState::Paused,
                    Some(reason.unwrap_or(PauseReason::User)),
                    Some(0),
                    Some("job paused before exit"),
                    None,
                );
            }
            Some((JobState::Cancelling, _)) => {
                self.finish_inner(
                    JobState::Cancelled,
                    None,
                    Some(0),
                    Some("job cancelled before exit"),
                    None,
                );
            }
            Some((JobState::Running, _)) => {
                self.finish_inner(
                    JobState::Failed,
                    None,
                    Some(1),
                    Some("job exited before completion"),
                    Some("EARLY_EXIT"),
                );
            }
            _ => {}
        }
        self.finished = true;
    }
}

/// Polling interval used while sleeping in thermal cooldown so cooperative pause/cancel,
/// deadline expiration, and AC power loss are observed promptly.
pub(crate) const COOLDOWN_POLL_SLICE: Duration = Duration::from_millis(200);

/// Outcome of [`sleep_interruptible_cooldown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CooldownInterrupt {
    Completed,
    Control(ControlRequest),
    DeadlineReached,
    PowerGateFailed(&'static str, String),
}

/// Sleep for `duration` in short slices, checking cooperative job control, optional deadline,
/// and optional AC power gate before each slice.
pub(crate) fn sleep_interruptible_cooldown<FControl, FPower>(
    duration: Duration,
    deadline: Option<Instant>,
    ac_power_only: bool,
    last_power_check: &mut Instant,
    power_check_interval: Duration,
    mut poll_control: FControl,
    mut check_power: FPower,
) -> CooldownInterrupt
where
    FControl: FnMut() -> ControlRequest,
    FPower: FnMut() -> PowerSourceState,
{
    let end = Instant::now().checked_add(duration);
    loop {
        let ctrl = poll_control();
        if ctrl != ControlRequest::None {
            return CooldownInterrupt::Control(ctrl);
        }

        let now = Instant::now();
        if deadline.is_some_and(|dl| now >= dl) {
            return CooldownInterrupt::DeadlineReached;
        }

        if ac_power_only && last_power_check.elapsed() >= power_check_interval {
            *last_power_check = now;
            if let Err((code, msg)) = evaluate_ac_power_gate(&check_power()) {
                return CooldownInterrupt::PowerGateFailed(code, msg);
            }
        }

        if let Some(end_at) = end {
            if now >= end_at {
                if ac_power_only {
                    *last_power_check = now;
                    if let Err((code, msg)) = evaluate_ac_power_gate(&check_power()) {
                        return CooldownInterrupt::PowerGateFailed(code, msg);
                    }
                }
                return CooldownInterrupt::Completed;
            }
            let mut slice = end_at.saturating_duration_since(now).min(COOLDOWN_POLL_SLICE);
            if let Some(dl) = deadline {
                slice = slice.min(dl.saturating_duration_since(now));
            }
            if !slice.is_zero() {
                std::thread::sleep(slice);
            }
        } else {
            let mut slice = COOLDOWN_POLL_SLICE;
            if let Some(dl) = deadline {
                slice = slice.min(dl.saturating_duration_since(now));
            }
            if !slice.is_zero() {
                std::thread::sleep(slice);
            }
        }
    }
}

#[cfg(test)]
mod tests;
