//! Dedicated job ledger (`jobs.db`), separate from the Catalog DB (Schema v11).
//!
//! Design contract: `docs/development/adr/0013-phase6-job-architecture.md` §2–§3.

mod types;

pub use types::{
    ControlRequest, JobAttempt, JobFilter, JobPriority, JobProgressUpdate, JobRecord,
    JobResourceSpec, JobState, NewJobInput, PauseReason, ResourceKind, ResumePolicy,
    SchedulableJob, ScheduleRunRecord, ScheduleTriggerInput, ScheduleTriggerOutcome,
};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior};
use serde::Deserialize;
use uuid::Uuid;
use wing_photovault_core::safety_lock::{LockMode, LockRequest, SafetyLockDir, SafetyLockGuard};

use crate::error::{DbError, DbResult};
use crate::repo::time::now_utc_ns;

pub const JOBS_SCHEMA_VERSION: i64 = 2;
const JOBS_V1_MIGRATION_NAME: &str = "jobs_v1_initial";
const JOBS_MIGRATION_NAME: &str = "jobs_v2_schedules";
const JOBS_SCHEMA_SQL: &str = include_str!("jobs/schema.sql");
const JOBS_V1_TO_V2_SQL: &str = "
CREATE TABLE IF NOT EXISTS schedule_runs (
    catalog_path TEXT NOT NULL CHECK(length(catalog_path) > 0),
    host_id TEXT NOT NULL CHECK(length(host_id) > 0),
    task_id TEXT NOT NULL CHECK(length(task_id) > 0),
    last_triggered_at INTEGER,
    last_job_id TEXT REFERENCES jobs(job_id) ON DELETE SET NULL,
    last_outcome TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0 CHECK(consecutive_failures >= 0),
    coalesced_missed INTEGER NOT NULL DEFAULT 0 CHECK(coalesced_missed >= 0),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY(catalog_path, host_id, task_id)
) STRICT;
CREATE INDEX IF NOT EXISTS idx_schedule_runs_catalog_host ON schedule_runs(catalog_path, host_id);
INSERT OR REPLACE INTO schema_migrations VALUES (2, 'jobs_v2_schedules', unixepoch() * 1000000000);
PRAGMA user_version = 2;
";

fn configure_jobs_conn(conn: &Connection) -> DbResult<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA temp_store = MEMORY;",
    )?;
    Ok(())
}

fn check_jobs_migration(conn: &Connection, version: i64, expected_name: &str) -> DbResult<()> {
    let migration_ok: Option<String> = conn
        .query_row(
            "SELECT name FROM schema_migrations WHERE version = ?1",
            params![version],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| DbError::UnsupportedSchema(format!("jobs.db missing schema_migrations: {e}")))?;
    if migration_ok.as_deref() != Some(expected_name) {
        return Err(DbError::UnsupportedSchema(format!(
            "jobs.db schema_migrations mismatch for v{version}: got {:?}, expected {:?}",
            migration_ok, expected_name
        )));
    }
    Ok(())
}

fn validate_jobs_schema(conn: &Connection) -> DbResult<()> {
    let uv: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if uv != JOBS_SCHEMA_VERSION {
        return Err(DbError::UnsupportedSchema(format!(
            "jobs.db user_version={uv}, expected {JOBS_SCHEMA_VERSION}"
        )));
    }
    check_jobs_migration(conn, JOBS_SCHEMA_VERSION, JOBS_MIGRATION_NAME)
}

fn validate_jobs_schema_allow_v1_read_only(conn: &Connection) -> DbResult<()> {
    let uv: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match uv {
        1 => check_jobs_migration(conn, 1, JOBS_V1_MIGRATION_NAME),
        JOBS_SCHEMA_VERSION => check_jobs_migration(conn, JOBS_SCHEMA_VERSION, JOBS_MIGRATION_NAME),
        other => Err(DbError::UnsupportedSchema(format!(
            "jobs.db user_version={other}, expected 1 or {JOBS_SCHEMA_VERSION}"
        ))),
    }
}

fn validate_or_migrate_jobs_schema(conn: &Connection) -> DbResult<()> {
    let uv: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match uv {
        1 => {
            check_jobs_migration(conn, 1, JOBS_V1_MIGRATION_NAME)?;
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(JOBS_V1_TO_V2_SQL)?;
            tx.commit()?;
            validate_jobs_schema(conn)
        }
        JOBS_SCHEMA_VERSION => check_jobs_migration(conn, JOBS_SCHEMA_VERSION, JOBS_MIGRATION_NAME),
        other => Err(DbError::UnsupportedSchema(format!(
            "jobs.db user_version={other}, expected {JOBS_SCHEMA_VERSION}"
        ))),
    }
}

fn i64_to_u64(val: i64) -> u64 {
    val.max(0) as u64
}

fn u64_to_i64(val: u64) -> i64 {
    val.min(i64::MAX as u64) as i64
}

fn parse_lock_mode(raw: &str) -> DbResult<LockMode> {
    match raw {
        "shared" => Ok(LockMode::Shared),
        "exclusive" => Ok(LockMode::Exclusive),
        other => Err(DbError::InvalidInput(format!(
            "unknown lock_mode: '{other}'"
        ))),
    }
}

/// Returns `true` when `args_json` encodes a version-1 resumable worker argv matching
/// `expected_op_type` with no forbidden flags or empty/NUL tokens.
pub fn is_resumable_args_json(args_json: &str, expected_op_type: &str) -> bool {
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

    #[derive(Deserialize)]
    struct WireArgs {
        schema_version: u32,
        argv: Vec<String>,
    }

    let Ok(parsed) = serde_json::from_str::<WireArgs>(args_json) else {
        return false;
    };
    if parsed.schema_version != 1 {
        return false;
    }
    let Some(subcmd) = parsed.argv.first() else {
        return false;
    };
    if !ALLOWED_WORKER_SUBCOMMANDS.contains(&subcmd.as_str()) || subcmd != expected_op_type {
        return false;
    }
    for tok in &parsed.argv {
        if tok.is_empty() || tok.contains('\0') {
            return false;
        }
        for forbidden in FORBIDDEN_WORKER_FLAGS {
            if tok == forbidden
                || tok
                    .strip_prefix(forbidden)
                    .is_some_and(|rest| rest.starts_with('='))
            {
                return false;
            }
        }
    }
    true
}

fn map_job_row(r: &Row<'_>) -> rusqlite::Result<JobRecord> {
    let op_type: String = r.get(4)?;
    let args_json: String = r.get(6)?;
    let state_raw: String = r.get(7)?;
    let pause_raw: Option<String> = r.get(8)?;
    let control_raw: String = r.get(9)?;
    let priority_raw: String = r.get(10)?;
    let resume_raw: String = r.get(11)?;

    let to_sql_err = |e: DbError| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(e),
        )
    };

    let resumable = is_resumable_args_json(&args_json, &op_type);

    Ok(JobRecord {
        job_id: r.get(0)?,
        catalog_path: r.get(1)?,
        catalog_id: r.get(2)?,
        host_id: r.get(3)?,
        op_type,
        op_group_id: r.get(5)?,
        args_json,
        resumable,
        state: JobState::parse(&state_raw).map_err(to_sql_err)?,
        pause_reason: match pause_raw {
            Some(s) => Some(PauseReason::parse(&s).map_err(to_sql_err)?),
            None => None,
        },
        control_request: ControlRequest::parse(&control_raw).map_err(to_sql_err)?,
        priority: JobPriority::parse(&priority_raw).map_err(to_sql_err)?,
        resume_policy: ResumePolicy::parse(&resume_raw).map_err(to_sql_err)?,
        phase: r.get(12)?,
        progress_done: i64_to_u64(r.get(13)?),
        progress_total: r.get::<_, Option<i64>>(14)?.map(i64_to_u64),
        progress_unit: r.get(15)?,
        bytes_done: i64_to_u64(r.get(16)?),
        bytes_total: r.get::<_, Option<i64>>(17)?.map(i64_to_u64),
        rate_bps: r.get::<_, Option<i64>>(18)?.map(i64_to_u64),
        eta_secs: r.get::<_, Option<i64>>(19)?.map(i64_to_u64),
        message: r.get(20)?,
        error_code: r.get(21)?,
        created_at: r.get(22)?,
        updated_at: r.get(23)?,
        started_at: r.get(24)?,
        finished_at: r.get(25)?,
        resources: Vec::new(),
    })
}

fn load_job_resources_batch(
    conn: &Connection,
    job_ids: &[String],
) -> DbResult<HashMap<String, Vec<JobResourceSpec>>> {
    let mut out: HashMap<String, Vec<JobResourceSpec>> = HashMap::new();
    if job_ids.is_empty() {
        return Ok(out);
    }
    for chunk in job_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT job_id, resource_kind, resource_id, lock_mode
             FROM job_resources
             WHERE job_id IN ({placeholders})
             ORDER BY job_id ASC, resource_kind ASC, resource_id ASC"
        );
        let binds: Vec<rusqlite::types::Value> = chunk.iter().cloned().map(Into::into).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (jid, kind_raw, id, mode_raw) = row?;
            out.entry(jid).or_default().push(JobResourceSpec {
                kind: ResourceKind::parse(&kind_raw)?,
                id,
                mode: parse_lock_mode(&mode_raw)?,
            });
        }
    }
    Ok(out)
}

/// Dedicated local SQLite WAL ledger for Phase 6 job orchestration.
pub struct JobsDatabase {
    conn: Connection,
}

impl JobsDatabase {
    /// Default path for `jobs.db` adjacent to the given catalog DB path:
    /// e.g. `.../wing-photovault.db` -> `.../wing-photovault-jobs.db`.
    pub fn default_path_for_catalog(catalog_db_path: &Path) -> PathBuf {
        let stem = catalog_db_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("wing-photovault");
        let parent = catalog_db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        parent.join(format!("{stem}-jobs.db"))
    }

    /// Open an existing `jobs.db` or atomically initialize a fresh one via a sibling temp file.
    ///
    /// Initializing into a private temp file and publishing via `hard_link` prevents concurrent
    /// `open_read_only` readers from ever observing an uninitialized `user_version=0` file.
    /// Fails closed **before** mutating persistent PRAGMAs (such as `journal_mode = WAL`) if
    /// `path` already contains tables or a non-zero `user_version` from an unknown/incompatible
    /// schema (such as a Catalog DB or unrelated SQLite file).
    pub fn open_or_create(path: &Path) -> DbResult<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        if !path.exists() {
            let tmp_path = parent.join(format!(
                ".jobs-init-{}-{}.tmp",
                std::process::id(),
                Uuid::now_v7()
            ));
            let init_res = (|| -> DbResult<()> {
                let tmp_conn = Connection::open_with_flags(
                    &tmp_path,
                    OpenFlags::SQLITE_OPEN_READ_WRITE
                        | OpenFlags::SQLITE_OPEN_CREATE
                        | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                tmp_conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
                tmp_conn.execute_batch(JOBS_SCHEMA_SQL)?;
                validate_jobs_schema(&tmp_conn)?;
                drop(tmp_conn);
                for suffix in ["-journal", "-wal", "-shm"] {
                    let _ = fs::remove_file(format!("{}{suffix}", tmp_path.display()));
                }
                match fs::hard_link(&tmp_path, path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                        if !path.exists() {
                            fs::rename(&tmp_path, path)?;
                        }
                        Ok(())
                    }
                    Err(e) => Err(e.into()),
                }
            })();
            let _ = fs::remove_file(&tmp_path);
            for suffix in ["-journal", "-wal", "-shm"] {
                let _ = fs::remove_file(format!("{}{suffix}", tmp_path.display()));
            }
            init_res?;
        }

        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        validate_or_migrate_jobs_schema(&conn)?;
        configure_jobs_conn(&conn)?;
        Ok(Self { conn })
    }

    /// Open an existing `jobs.db` for read-write control/maintenance **without** `SQLITE_OPEN_CREATE`.
    ///
    /// Validates the schema on the same connection before applying any persistent PRAGMAs
    /// (e.g. `journal_mode = WAL`), so misconfigured non-jobs SQLite files are never mutated.
    pub fn open_existing(path: &Path) -> DbResult<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        validate_or_migrate_jobs_schema(&conn)?;
        configure_jobs_conn(&conn)?;
        Ok(Self { conn })
    }

    /// Open an existing `jobs.db` in read-only mode (for monitoring commands).
    pub fn open_read_only(path: &Path) -> DbResult<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        validate_jobs_schema_allow_v1_read_only(&conn)?;
        Ok(Self { conn })
    }

    /// Create a new job in `Queued` state along with its declared resources.
    pub fn create_job(&self, input: &NewJobInput) -> DbResult<JobRecord> {
        if input.catalog_path.trim().is_empty() {
            return Err(DbError::InvalidInput("catalog_path must not be empty".into()));
        }
        if input.host_id.trim().is_empty() {
            return Err(DbError::InvalidInput("host_id must not be empty".into()));
        }
        if input.op_type.trim().is_empty() {
            return Err(DbError::InvalidInput("op_type must not be empty".into()));
        }

        let job_id = Uuid::now_v7().to_string();
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO jobs (
                job_id, catalog_path, catalog_id, host_id, op_type, op_group_id,
                args_json, state, pause_reason, control_request, priority, resume_policy,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', NULL, 'none', ?8, ?9, ?10, ?10)",
            params![
                job_id,
                input.catalog_path,
                input.catalog_id,
                input.host_id,
                input.op_type,
                input.op_group_id,
                input.args_json,
                input.priority.as_str(),
                input.resume_policy.as_str(),
                now,
            ],
        )?;
        {
            let mut ins_res = tx.prepare_cached(
                "INSERT INTO job_resources (job_id, resource_kind, resource_id, lock_mode)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(job_id, resource_kind, resource_id) DO UPDATE SET
                     lock_mode = CASE
                         WHEN excluded.lock_mode = 'exclusive' OR job_resources.lock_mode = 'exclusive'
                         THEN 'exclusive'
                         ELSE 'shared'
                     END",
            )?;
            for r in &input.resources {
                ins_res.execute(params![job_id, r.kind.as_str(), r.id, r.mode.as_str()])?;
            }
        }
        tx.commit()?;
        self.get_job(&job_id)?
            .ok_or_else(|| DbError::InvalidInput(format!("created job '{job_id}' not found")))
    }

    /// Persist additional resource declarations for an existing job (e.g., dynamically discovered
    /// source storages in `backup` or backup storages verified during `archive-evict`).
    pub fn add_job_resources(
        &self,
        job_id: &str,
        resources: &[JobResourceSpec],
    ) -> DbResult<()> {
        if resources.is_empty() {
            return Ok(());
        }
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let exists: Option<String> = tx
            .query_row(
                "SELECT job_id FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(DbError::InvalidInput(format!("unknown job_id '{job_id}'")));
        }
        {
            let mut ins_res = tx.prepare_cached(
                "INSERT INTO job_resources (job_id, resource_kind, resource_id, lock_mode)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(job_id, resource_kind, resource_id) DO UPDATE SET
                     lock_mode = CASE
                         WHEN excluded.lock_mode = 'exclusive' OR job_resources.lock_mode = 'exclusive'
                         THEN 'exclusive'
                         ELSE 'shared'
                     END",
            )?;
            for r in resources {
                ins_res.execute(params![job_id, r.kind.as_str(), r.id, r.mode.as_str()])?;
            }
        }
        tx.execute(
            "UPDATE jobs SET updated_at = ?1 WHERE job_id = ?2",
            params![now, job_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Transition a `Queued` job to `Running` and record a new execution attempt with a fresh
    /// `attempt_id` and `worker_token`.
    ///
    /// Acquires the attempt's OS exclusive lock **before** committing `running` to `jobs.db` so
    /// another connection calling `detect_interrupted_jobs` immediately after commit can never
    /// observe a `running` attempt without a held lock. Returns both the `JobAttempt` and the
    /// `SafetyLockGuard` that the worker must keep alive until the attempt finishes.
    pub fn start_attempt(
        &self,
        job_id: &str,
        pid: u32,
        lock_dir: &SafetyLockDir,
    ) -> DbResult<(JobAttempt, SafetyLockGuard)> {
        self.try_start_attempt_for_state(job_id, pid, lock_dir, JobState::Running)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "cannot transition job '{job_id}' to 'running': job missing or state changed"
                ))
            })
    }

    /// Transition an `Interrupted` job to `Recovering` with a dedicated attempt record and held
    /// OS exclusive lock so `detect_interrupted_jobs` treats the live recovery worker as alive
    /// while the guard is held and detects a crash once the guard is released.
    pub fn start_recovery_attempt(
        &self,
        job_id: &str,
        pid: u32,
        lock_dir: &SafetyLockDir,
    ) -> DbResult<(JobAttempt, SafetyLockGuard)> {
        self.try_start_recovery_attempt(job_id, pid, lock_dir)?
            .ok_or_else(|| {
                DbError::InvalidInput(format!(
                    "cannot transition job '{job_id}' to 'recovering': job missing or state changed"
                ))
            })
    }

    /// Variant of [`Self::start_recovery_attempt`] that returns `Ok(None)` when the job was
    /// missing or concurrently transitioned out of `Interrupted`, while propagating real lock,
    /// I/O, and SQLite errors as `Err`.
    pub fn try_start_recovery_attempt(
        &self,
        job_id: &str,
        pid: u32,
        lock_dir: &SafetyLockDir,
    ) -> DbResult<Option<(JobAttempt, SafetyLockGuard)>> {
        self.try_start_attempt_for_state(job_id, pid, lock_dir, JobState::Recovering)
    }

    fn try_start_attempt_for_state(
        &self,
        job_id: &str,
        pid: u32,
        lock_dir: &SafetyLockDir,
        target_state: JobState,
    ) -> DbResult<Option<(JobAttempt, SafetyLockGuard)>> {
        let now = now_utc_ns()?;
        let attempt_id = Uuid::now_v7().to_string();
        let worker_token = Uuid::now_v7().to_string();

        // Acquire the attempt OS lock before publishing the live state to jobs.db.
        let guard = lock_dir
            .try_acquire(&LockRequest::new().with_attempt(&attempt_id))
            .map_err(|e| {
                DbError::InvalidInput(format!(
                    "failed to acquire attempt lock for '{attempt_id}': {e}"
                ))
            })?;

        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(current_state): Option<String> = tx
            .query_row(
                "SELECT state FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let state = JobState::parse(&current_state)?;
        if !state.can_transition_to(target_state) {
            return Ok(None);
        }

        // Close any stale unfinished prior attempt rows (e.g. if a previous worker crashed
        // between state transition and finish_attempt) before inserting the new attempt.
        tx.execute(
            "UPDATE job_attempts
             SET finished_at = ?1,
                 heartbeat_at = ?1,
                 error_message = COALESCE(error_message, 'superseded by newer attempt')
             WHERE job_id = ?2 AND finished_at IS NULL",
            params![now, job_id],
        )?;

        let next_no: i64 = tx.query_row(
            "SELECT COALESCE(MAX(attempt_no), 0) + 1 FROM job_attempts WHERE job_id = ?1",
            params![job_id],
            |r| r.get(0),
        )?;

        if target_state == JobState::Recovering {
            // Preserve pending stop requests (cancel / user pause) while recovering so a crash
            // during recovery never loses them across a subsequent `detect_interrupted_jobs`.
            tx.execute(
                "UPDATE jobs
                 SET state = ?1,
                     started_at = COALESCE(started_at, ?2),
                     updated_at = ?2
                 WHERE job_id = ?3",
                params![target_state.as_str(), now, job_id],
            )?;
        } else {
            tx.execute(
                "UPDATE jobs
                 SET state = ?1,
                     pause_reason = NULL,
                     control_request = 'none',
                     started_at = COALESCE(started_at, ?2),
                     updated_at = ?2
                 WHERE job_id = ?3",
                params![target_state.as_str(), now, job_id],
            )?;
        }
        tx.execute(
            "INSERT INTO job_attempts (
                attempt_id, job_id, attempt_no, worker_token, pid, started_at, heartbeat_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![attempt_id, job_id, next_no, worker_token, pid as i64, now],
        )?;
        tx.commit()?;

        Ok(Some((
            JobAttempt {
                attempt_id,
                job_id: job_id.to_string(),
                attempt_no: next_no,
                worker_token,
                pid,
                started_at: now,
                heartbeat_at: now,
                finished_at: None,
                exit_code: None,
                error_message: None,
            },
            guard,
        )))
    }

    /// Update job progress summary and attempt heartbeat.
    ///
    /// Enforces inside a single `IMMEDIATE` transaction that:
    /// 1. The job is currently in a live worker state (`Running`/`Pausing`/`Cancelling`/`Recovering`).
    /// 2. `attempt_id` matches the job's **latest** attempt (`ORDER BY attempt_no DESC LIMIT 1`)
    ///    and that attempt is still unfinished (`finished_at IS NULL`).
    pub fn update_progress(
        &self,
        job_id: &str,
        attempt_id: &str,
        update: &JobProgressUpdate,
    ) -> DbResult<()> {
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current_raw: String = tx
            .query_row(
                "SELECT state FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown job_id '{job_id}'")))?;
        let current = JobState::parse(&current_raw)?;
        if !current.is_live_worker_state() {
            return Err(DbError::InvalidInput(format!(
                "refusing progress update for job '{job_id}' in non-live state '{}'",
                current.as_str()
            )));
        }

        let latest_attempt: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT attempt_id, finished_at
                 FROM job_attempts
                 WHERE job_id = ?1
                 ORDER BY attempt_no DESC LIMIT 1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match latest_attempt {
            Some((latest_id, None)) if latest_id == attempt_id => {}
            _ => {
                return Err(DbError::InvalidInput(format!(
                    "refusing progress update: attempt '{attempt_id}' is not the latest active attempt for job '{job_id}'"
                )));
            }
        }

        tx.execute(
            "UPDATE job_attempts
             SET heartbeat_at = ?1
             WHERE attempt_id = ?2 AND job_id = ?3 AND finished_at IS NULL",
            params![now, attempt_id, job_id],
        )?;

        tx.execute(
            "UPDATE jobs
             SET phase = COALESCE(?1, phase),
                 progress_done = ?2,
                 progress_total = ?3,
                 progress_unit = COALESCE(?4, progress_unit),
                 bytes_done = ?5,
                 bytes_total = ?6,
                 rate_bps = ?7,
                 eta_secs = ?8,
                 message = COALESCE(?9, message),
                 updated_at = ?10
             WHERE job_id = ?11",
            params![
                update.phase,
                u64_to_i64(update.progress_done),
                update.progress_total.map(u64_to_i64),
                update.progress_unit,
                u64_to_i64(update.bytes_done),
                update.bytes_total.map(u64_to_i64),
                update.rate_bps.map(u64_to_i64),
                update.eta_secs.map(u64_to_i64),
                update.message,
                now,
                job_id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Issue a cooperative control request (`Pause` or `Cancel`) for a job.
    ///
    /// Transitions `Running` -> `Pausing`/`Cancelling`, `Pausing` -> `Cancelling`,
    /// or `Queued`/`Paused`/`Blocked` -> `Cancelled` directly when cancelling.
    pub fn request_control(
        &self,
        job_id: &str,
        request: ControlRequest,
        pause_reason: Option<PauseReason>,
    ) -> DbResult<JobState> {
        if request == ControlRequest::None {
            return Err(DbError::InvalidInput(
                "control_request must be 'pause' or 'cancel'".into(),
            ));
        }
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current_raw: String = tx
            .query_row(
                "SELECT state FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown job_id '{job_id}'")))?;
        let current = JobState::parse(&current_raw)?;

        let next = match (current, request) {
            (JobState::Running, ControlRequest::Pause) => JobState::Pausing,
            (JobState::Running | JobState::Pausing, ControlRequest::Cancel) => {
                JobState::Cancelling
            }
            (JobState::Queued | JobState::Paused | JobState::Blocked, ControlRequest::Cancel) => {
                JobState::Cancelled
            }
            _ => {
                return Err(DbError::InvalidInput(format!(
                    "cannot request '{}' for job '{job_id}' in state '{}'",
                    request.as_str(),
                    current.as_str()
                )));
            }
        };

        let finished_at = if next.is_terminal() { Some(now) } else { None };
        let stored_pause_reason = if request == ControlRequest::Pause {
            Some(pause_reason.unwrap_or(PauseReason::User).as_str())
        } else {
            None
        };

        tx.execute(
            "UPDATE jobs
             SET state = ?1,
                 control_request = ?2,
                 pause_reason = CASE WHEN ?3 IS NOT NULL THEN ?3 ELSE pause_reason END,
                 finished_at = COALESCE(?4, finished_at),
                 updated_at = ?5
             WHERE job_id = ?6",
            params![
                next.as_str(),
                request.as_str(),
                stored_pause_reason,
                finished_at,
                now,
                job_id,
            ],
        )?;
        tx.commit()?;
        Ok(next)
    }

    pub fn read_control_request(&self, job_id: &str) -> DbResult<ControlRequest> {
        let raw: String = self
            .conn
            .query_row(
                "SELECT control_request FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown job_id '{job_id}'")))?;
        ControlRequest::parse(&raw)
    }

    /// Transition a job to `next_state`, enforcing the ADR 0013 state transition matrix.
    ///
    /// Transitions into `Running` or `Recovering` require acquiring a dedicated attempt lock and
    /// must go through `start_attempt` / `start_recovery_attempt`.
    pub fn transition_state(
        &self,
        job_id: &str,
        next_state: JobState,
        pause_reason: Option<PauseReason>,
        message: Option<&str>,
        error_code: Option<&str>,
    ) -> DbResult<()> {
        if matches!(next_state, JobState::Running | JobState::Recovering) {
            return Err(DbError::InvalidInput(format!(
                "cannot transition to '{}' via transition_state; use start_attempt / start_recovery_attempt to acquire an attempt lock",
                next_state.as_str()
            )));
        }
        if next_state == JobState::Paused && pause_reason.is_none() {
            return Err(DbError::InvalidInput(
                "transitioning to 'paused' requires an explicit pause_reason ('user' or 'preempted')"
                    .into(),
            ));
        }

        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::apply_state_transition_in_tx(
            &tx,
            job_id,
            next_state,
            pause_reason,
            message,
            error_code,
            now,
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically transition `job_id` to `next_state` and close `attempt_id` in the same
    /// `IMMEDIATE` transaction, preventing an unfinished attempt row if the process crashes
    /// between state transition and attempt finalization.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_attempt_and_transition(
        &self,
        job_id: &str,
        attempt_id: &str,
        next_state: JobState,
        pause_reason: Option<PauseReason>,
        exit_code: Option<i32>,
        message: Option<&str>,
        error_code: Option<&str>,
    ) -> DbResult<()> {
        if next_state.is_live_worker_state() {
            return Err(DbError::InvalidInput(format!(
                "cannot finish attempt while transitioning into live state '{}'",
                next_state.as_str()
            )));
        }
        if next_state == JobState::Paused && pause_reason.is_none() {
            return Err(DbError::InvalidInput(
                "transitioning to 'paused' requires an explicit pause_reason ('user' or 'preempted')"
                    .into(),
            ));
        }

        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current_raw: String = tx
            .query_row(
                "SELECT state FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown job_id '{job_id}'")))?;
        let current = JobState::parse(&current_raw)?;
        if !current.is_live_worker_state() {
            return Err(DbError::InvalidInput(format!(
                "refusing finish_attempt_and_transition for job '{job_id}' in non-live state '{}'",
                current.as_str()
            )));
        }

        let latest_attempt: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT attempt_id, finished_at FROM job_attempts
                 WHERE job_id = ?1
                 ORDER BY attempt_no DESC LIMIT 1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match latest_attempt {
            Some((latest_id, None)) if latest_id == attempt_id => {}
            Some((latest_id, Some(_))) if latest_id == attempt_id => {
                return Err(DbError::InvalidInput(format!(
                    "refusing finish_attempt_and_transition: attempt '{attempt_id}' is already finished for job '{job_id}'"
                )));
            }
            _ => {
                return Err(DbError::InvalidInput(format!(
                    "refusing finish_attempt_and_transition: attempt '{attempt_id}' is not the latest active attempt for job '{job_id}'"
                )));
            }
        }

        Self::apply_state_transition_in_tx(
            &tx,
            job_id,
            next_state,
            pause_reason,
            message,
            error_code,
            now,
        )?;

        let updated = tx.execute(
            "UPDATE job_attempts
             SET finished_at = ?1,
                 heartbeat_at = ?1,
                 exit_code = COALESCE(?2, exit_code),
                 error_message = COALESCE(?3, error_message)
             WHERE attempt_id = ?4 AND job_id = ?5 AND finished_at IS NULL",
            params![now, exit_code, message, attempt_id, job_id],
        )?;
        if updated == 0 {
            return Err(DbError::InvalidInput(format!(
                "attempt_id '{attempt_id}' is not active for job '{job_id}'"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically resolve concurrent control requests (`Cancel` priority over `Paused`/`Completed`)
    /// and close `attempt_id` inside the same `IMMEDIATE` transaction.
    ///
    /// Returns the effective state committed to `jobs.state`.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_attempt_resolving_control(
        &self,
        job_id: &str,
        attempt_id: &str,
        desired_next_state: JobState,
        pause_reason: Option<PauseReason>,
        exit_code: Option<i32>,
        message: Option<&str>,
        error_code: Option<&str>,
    ) -> DbResult<JobState> {
        if desired_next_state.is_live_worker_state() {
            return Err(DbError::InvalidInput(format!(
                "cannot finish attempt while transitioning into live state '{}'",
                desired_next_state.as_str()
            )));
        }

        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT state, pause_reason FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((current_raw, current_pause_raw)) = row else {
            return Err(DbError::InvalidInput(format!("unknown job_id '{job_id}'")));
        };
        let current = JobState::parse(&current_raw)?;
        if !current.is_live_worker_state() {
            return Err(DbError::InvalidInput(format!(
                "refusing finish_attempt_resolving_control for job '{job_id}' in non-live state '{}'",
                current.as_str()
            )));
        }
        let current_pause_reason = match current_pause_raw {
            Some(s) => Some(PauseReason::parse(&s)?),
            None => None,
        };

        let latest_attempt: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT attempt_id, finished_at FROM job_attempts
                 WHERE job_id = ?1
                 ORDER BY attempt_no DESC LIMIT 1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match latest_attempt {
            Some((latest_id, None)) if latest_id == attempt_id => {}
            Some((latest_id, Some(_))) if latest_id == attempt_id => {
                return Err(DbError::InvalidInput(format!(
                    "refusing finish_attempt_resolving_control: attempt '{attempt_id}' is already finished for job '{job_id}'"
                )));
            }
            _ => {
                return Err(DbError::InvalidInput(format!(
                    "refusing finish_attempt_resolving_control: attempt '{attempt_id}' is not the latest active attempt for job '{job_id}'"
                )));
            }
        }

        let (effective_state, effective_pause_reason, effective_exit_code) =
            if current == JobState::Cancelling
                && matches!(
                    desired_next_state,
                    JobState::Completed | JobState::Paused | JobState::Cancelled
                )
            {
                (JobState::Cancelled, None, Some(0))
            } else if desired_next_state == JobState::Paused {
                (
                    JobState::Paused,
                    Some(
                        pause_reason
                            .or(current_pause_reason)
                            .unwrap_or(PauseReason::User),
                    ),
                    exit_code,
                )
            } else {
                (desired_next_state, pause_reason, exit_code)
            };

        Self::apply_state_transition_in_tx(
            &tx,
            job_id,
            effective_state,
            effective_pause_reason,
            message,
            error_code,
            now,
        )?;

        let updated = tx.execute(
            "UPDATE job_attempts
             SET finished_at = ?1,
                 heartbeat_at = ?1,
                 exit_code = COALESCE(?2, exit_code),
                 error_message = COALESCE(?3, error_message)
             WHERE attempt_id = ?4 AND job_id = ?5 AND finished_at IS NULL",
            params![now, effective_exit_code, message, attempt_id, job_id],
        )?;
        if updated == 0 {
            return Err(DbError::InvalidInput(format!(
                "attempt_id '{attempt_id}' is not active for job '{job_id}'"
            )));
        }
        tx.commit()?;
        Ok(effective_state)
    }

    fn apply_state_transition_in_tx(
        tx: &rusqlite::Transaction<'_>,
        job_id: &str,
        next_state: JobState,
        pause_reason: Option<PauseReason>,
        message: Option<&str>,
        error_code: Option<&str>,
        now: i64,
    ) -> DbResult<()> {
        let current_raw: String = tx
            .query_row(
                "SELECT state FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown job_id '{job_id}'")))?;
        let current = JobState::parse(&current_raw)?;
        if !current.can_transition_to(next_state) {
            return Err(DbError::InvalidInput(format!(
                "invalid job state transition for '{job_id}': '{}' -> '{}'",
                current.as_str(),
                next_state.as_str()
            )));
        }

        let stored_pause_reason = if next_state == JobState::Paused {
            pause_reason.map(PauseReason::as_str)
        } else {
            None
        };
        let reset_control = matches!(
            next_state,
            JobState::Queued
                | JobState::Paused
                | JobState::Completed
                | JobState::Cancelled
                | JobState::Failed
                | JobState::Blocked
        );
        let finished_at = if next_state.is_terminal() {
            Some(now)
        } else {
            None
        };

        tx.execute(
            "UPDATE jobs
             SET state = ?1,
                 pause_reason = ?2,
                 control_request = CASE WHEN ?3 THEN 'none' ELSE control_request END,
                 message = COALESCE(?4, message),
                 error_code = COALESCE(?5, error_code),
                 finished_at = COALESCE(?6, finished_at),
                 updated_at = ?7
             WHERE job_id = ?8",
            params![
                next_state.as_str(),
                stored_pause_reason,
                reset_control,
                message,
                error_code,
                finished_at,
                now,
                job_id,
            ],
        )?;
        Ok(())
    }

    pub fn finish_attempt(
        &self,
        attempt_id: &str,
        exit_code: Option<i32>,
        error_message: Option<&str>,
    ) -> DbResult<()> {
        let now = now_utc_ns()?;
        let updated = self.conn.execute(
            "UPDATE job_attempts
             SET finished_at = COALESCE(finished_at, ?1),
                 heartbeat_at = ?1,
                 exit_code = COALESCE(?2, exit_code),
                 error_message = COALESCE(?3, error_message)
             WHERE attempt_id = ?4",
            params![now, exit_code, error_message, attempt_id],
        )?;
        if updated == 0 {
            return Err(DbError::InvalidInput(format!(
                "unknown attempt_id '{attempt_id}'"
            )));
        }
        Ok(())
    }

    /// Inspect live jobs (`Running`/`Pausing`/`Cancelling`/`Recovering`) scoped to the given
    /// `(catalog_path, host_id)` and transition any whose latest attempt OS lock in `lock_dir` is
    /// no longer held to `Interrupted`.
    ///
    /// Re-verifies both job state and latest `attempt_id` inside an `IMMEDIATE` write transaction
    /// before updating so a concurrent pause/requeue/restart cannot cause a newer live attempt to
    /// be marked interrupted based on an older attempt's released lock.
    pub fn detect_interrupted_jobs(
        &self,
        catalog_path: &str,
        host_id: &str,
        lock_dir: &SafetyLockDir,
    ) -> DbResult<Vec<String>> {
        let candidates: Vec<(String, Option<String>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT j.job_id,
                        (SELECT a.attempt_id FROM job_attempts a
                         WHERE a.job_id = j.job_id
                         ORDER BY a.attempt_no DESC LIMIT 1)
                 FROM jobs j
                 WHERE j.catalog_path = ?1
                   AND j.host_id = ?2
                   AND j.state IN ('running', 'pausing', 'cancelling', 'recovering')",
            )?;
            let rows = stmt.query_map(params![catalog_path, host_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut interrupted = Vec::new();
        for (job_id, expected_attempt) in candidates {
            if self.try_mark_interrupted_if_matching(
                &job_id,
                expected_attempt.as_deref(),
                lock_dir,
            )? {
                interrupted.push(job_id);
            }
        }
        Ok(interrupted)
    }

    /// Atomically verify inside an `IMMEDIATE` transaction that `job_id` is still in a live
    /// worker state, still has `expected_attempt_id` as its latest attempt, and that its OS lock
    /// is not held; if all hold, transition to `Interrupted` and close the attempt in the same tx.
    pub(crate) fn try_mark_interrupted_if_matching(
        &self,
        job_id: &str,
        expected_attempt_id: Option<&str>,
        lock_dir: &SafetyLockDir,
    ) -> DbResult<bool> {
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;

        let row: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT state, control_request, pause_reason FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((current_raw, ctrl_raw, pause_raw)) = row else {
            return Ok(false);
        };
        let current = JobState::parse(&current_raw)?;
        let ctrl = ControlRequest::parse(&ctrl_raw)?;
        let pause_reason = pause_raw
            .as_deref()
            .map(PauseReason::parse)
            .transpose()?;
        if !current.is_live_worker_state() || !current.can_transition_to(JobState::Interrupted) {
            return Ok(false);
        }

        let latest_attempt: Option<String> = tx
            .query_row(
                "SELECT attempt_id FROM job_attempts
                 WHERE job_id = ?1
                 ORDER BY attempt_no DESC LIMIT 1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?;
        if latest_attempt.as_deref() != expected_attempt_id {
            return Ok(false);
        }

        let alive = match latest_attempt.as_deref() {
            Some(att_id) => lock_dir.is_attempt_alive(att_id).map_err(|e| {
                DbError::InvalidInput(format!("failed to probe attempt lock '{att_id}': {e}"))
            })?,
            None => false,
        };
        if alive {
            return Ok(false);
        }

        // Preserve pending cancel / pause requests across interruption so auto-resume never
        // re-queues a job the user had already asked to stop.
        let (preserved_control, preserved_pause_reason) =
            if current == JobState::Cancelling || ctrl == ControlRequest::Cancel {
                ("cancel", None)
            } else if current == JobState::Pausing || ctrl == ControlRequest::Pause {
                let reason = match pause_reason {
                    Some(PauseReason::Preempted) => "preempted",
                    _ => "user",
                };
                ("pause", Some(reason))
            } else {
                ("none", None)
            };

        tx.execute(
            "UPDATE jobs
             SET state = 'interrupted',
                 control_request = ?1,
                 pause_reason = ?2,
                 message = 'worker attempt lock not held; marked interrupted',
                 error_code = 'WORKER_INTERRUPTED',
                 updated_at = ?3
             WHERE job_id = ?4",
            params![preserved_control, preserved_pause_reason, now, job_id],
        )?;
        if let Some(att_id) = latest_attempt.as_deref() {
            let updated = tx.execute(
                "UPDATE job_attempts
                 SET finished_at = COALESCE(finished_at, ?1),
                     heartbeat_at = ?1,
                     error_message = COALESCE(error_message, 'worker exited without closing attempt')
                 WHERE attempt_id = ?2",
                params![now, att_id],
            )?;
            if updated == 0 {
                return Err(DbError::InvalidInput(format!(
                    "attempt_id '{att_id}' disappeared while marking job '{job_id}' interrupted"
                )));
            }
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn get_job(&self, job_id: &str) -> DbResult<Option<JobRecord>> {
        let mut job = self
            .conn
            .query_row(
                "SELECT job_id, catalog_path, catalog_id, host_id, op_type, op_group_id,
                        args_json, state, pause_reason, control_request, priority, resume_policy,
                        phase, progress_done, progress_total, progress_unit,
                        bytes_done, bytes_total, rate_bps, eta_secs,
                        message, error_code, created_at, updated_at, started_at, finished_at
                 FROM jobs WHERE job_id = ?1",
                params![job_id],
                map_job_row,
            )
            .optional()?;
        if let Some(ref mut rec) = job {
            let mut res_map =
                load_job_resources_batch(&self.conn, std::slice::from_ref(&rec.job_id))?;
            rec.resources = res_map.remove(&rec.job_id).unwrap_or_default();
        }
        Ok(job)
    }

    pub fn list_jobs(&self, filter: &JobFilter) -> DbResult<Vec<JobRecord>> {
        let mut sql = String::from(
            "SELECT job_id, catalog_path, catalog_id, host_id, op_type, op_group_id,
                    args_json, state, pause_reason, control_request, priority, resume_policy,
                    phase, progress_done, progress_total, progress_unit,
                    bytes_done, bytes_total, rate_bps, eta_secs,
                    message, error_code, created_at, updated_at, started_at, finished_at
             FROM jobs WHERE 1=1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(ref cp) = filter.catalog_path {
            sql.push_str(" AND catalog_path = ?");
            binds.push(cp.clone().into());
        }
        if !filter.states.is_empty() {
            let placeholders = vec!["?"; filter.states.len()].join(", ");
            sql.push_str(&format!(" AND state IN ({placeholders})"));
            for st in &filter.states {
                binds.push(st.as_str().to_string().into());
            }
        }
        sql.push_str(" ORDER BY updated_at DESC, job_id DESC");
        if let Some(limit) = filter.limit {
            sql.push_str(" LIMIT ?");
            binds.push((limit as i64).into());
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), map_job_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        let job_ids: Vec<String> = out.iter().map(|j| j.job_id.clone()).collect();
        let mut res_map = load_job_resources_batch(&self.conn, &job_ids)?;
        for rec in &mut out {
            rec.resources = res_map.remove(&rec.job_id).unwrap_or_default();
        }
        Ok(out)
    }

    /// Return the most recently updated `limit` job summaries strictly filtered by
    /// `(catalog_path, host_id)` in SQL, skipping `args_json` and `job_resources` and compacting
    /// free-form strings for Local IPC framing.
    pub fn list_recent_job_summaries(
        &self,
        catalog_path: &str,
        host_id: &str,
        limit: usize,
    ) -> DbResult<Vec<wing_photovault_core::ipc::DaemonJobSummary>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT job_id, op_type, state, pause_reason, priority, phase,
                    progress_done, progress_total, progress_unit,
                    bytes_done, bytes_total, rate_bps, eta_secs,
                    message, error_code, created_at, updated_at, started_at, finished_at,
                    args_json
             FROM jobs
             WHERE catalog_path = ?1 AND host_id = ?2
             ORDER BY updated_at DESC, job_id DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![catalog_path, host_id, limit as i64], |r| {
            let op_type: String = r.get(1)?;
            let args_json: String = r.get(19)?;
            let resumable = is_resumable_args_json(&args_json, &op_type);
            Ok(wing_photovault_core::ipc::DaemonJobSummary {
                job_id: r.get(0)?,
                op_type,
                state: r.get(2)?,
                pause_reason: r.get(3)?,
                priority: r.get(4)?,
                phase: r.get(5)?,
                progress_done: i64_to_u64(r.get(6)?),
                progress_total: r.get::<_, Option<i64>>(7)?.map(i64_to_u64),
                progress_unit: r.get(8)?,
                bytes_done: i64_to_u64(r.get(9)?),
                bytes_total: r.get::<_, Option<i64>>(10)?.map(i64_to_u64),
                rate_bps: r.get::<_, Option<i64>>(11)?.map(i64_to_u64),
                eta_secs: r.get::<_, Option<i64>>(12)?.map(i64_to_u64),
                message: r.get(13)?,
                error_code: r.get(14)?,
                created_at: r.get(15)?,
                updated_at: r.get(16)?,
                started_at: r.get(17)?,
                finished_at: r.get(18)?,
                resumable,
            }
            .compact_for_ipc())
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_attempts(&self, job_id: &str) -> DbResult<Vec<JobAttempt>> {
        let mut stmt = self.conn.prepare(
            "SELECT attempt_id, job_id, attempt_no, worker_token, pid,
                    started_at, heartbeat_at, finished_at, exit_code, error_message
             FROM job_attempts
             WHERE job_id = ?1
             ORDER BY attempt_no ASC",
        )?;
        let rows = stmt.query_map(params![job_id], |r| {
            Ok(JobAttempt {
                attempt_id: r.get(0)?,
                job_id: r.get(1)?,
                attempt_no: r.get(2)?,
                worker_token: r.get(3)?,
                pid: r.get::<_, i64>(4)?.max(0) as u32,
                started_at: r.get(5)?,
                heartbeat_at: r.get(6)?,
                finished_at: r.get(7)?,
                exit_code: r.get(8)?,
                error_message: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Count `Completed` / `Cancelled` jobs eligible for purging under the exact same scope and
    /// retention predicate as `purge_finished_jobs` (O(1) Rust memory; avoids materializing rows).
    pub fn count_purgeable_finished_jobs(
        &self,
        catalog_path: Option<&str>,
        older_than_ns: i64,
        keep_recent: usize,
    ) -> DbResult<u64> {
        let count: i64 = match catalog_path {
            Some(cp) => self.conn.query_row(
                "SELECT COUNT(*) FROM jobs
                 WHERE catalog_path = ?1
                   AND state IN ('completed', 'cancelled')
                   AND finished_at IS NOT NULL
                   AND finished_at < ?2
                   AND job_id NOT IN (
                       SELECT job_id FROM jobs
                       WHERE catalog_path = ?1
                         AND state IN ('completed', 'cancelled')
                         AND finished_at IS NOT NULL
                       ORDER BY finished_at DESC, job_id DESC
                       LIMIT ?3
                   )",
                params![cp, older_than_ns, keep_recent as i64],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COUNT(*) FROM jobs
                 WHERE state IN ('completed', 'cancelled')
                   AND finished_at IS NOT NULL
                   AND finished_at < ?1
                   AND job_id NOT IN (
                       SELECT job_id FROM jobs
                       WHERE state IN ('completed', 'cancelled')
                         AND finished_at IS NOT NULL
                       ORDER BY finished_at DESC, job_id DESC
                       LIMIT ?2
                   )",
                params![older_than_ns, keep_recent as i64],
                |r| r.get(0),
            )?,
        };
        Ok(i64_to_u64(count))
    }

    /// Count currently queued jobs scoped to `(catalog_path, host_id)`.
    pub fn count_queued_jobs(&self, catalog_path: &str, host_id: &str) -> DbResult<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM jobs
             WHERE catalog_path = ?1 AND host_id = ?2 AND state = 'queued'",
            params![catalog_path, host_id],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Atomically enforce the per-`(catalog_path, host_id)` queued job limit and insert a new
    /// `Queued` job (with its `job_resources`) in a single `IMMEDIATE` transaction.
    pub fn enqueue_job_with_limit(
        &self,
        input: &NewJobInput,
        max_queued_jobs: usize,
    ) -> DbResult<JobRecord> {
        if max_queued_jobs == 0 {
            return Err(DbError::InvalidInput(
                "max_queued_jobs must be >= 1".into(),
            ));
        }
        if input.catalog_path.trim().is_empty() {
            return Err(DbError::InvalidInput(
                "catalog_path must not be empty".into(),
            ));
        }
        if input.host_id.trim().is_empty() {
            return Err(DbError::InvalidInput("host_id must not be empty".into()));
        }
        if input.op_type.trim().is_empty() {
            return Err(DbError::InvalidInput("op_type must not be empty".into()));
        }

        let job_id = Uuid::now_v7().to_string();
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let queued_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM jobs
             WHERE catalog_path = ?1 AND host_id = ?2 AND state = 'queued'",
            params![input.catalog_path, input.host_id],
            |r| r.get(0),
        )?;
        if queued_count.max(0) as usize >= max_queued_jobs {
            return Err(DbError::InvalidInput(format!(
                "job queue is full ({queued_count}/{max_queued_jobs}); wait for queued jobs to finish or raise [jobs].max_queued_jobs"
            )));
        }

        tx.execute(
            "INSERT INTO jobs (
                job_id, catalog_path, catalog_id, host_id, op_type, op_group_id,
                args_json, state, pause_reason, control_request, priority, resume_policy,
                created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', NULL, 'none', ?8, ?9, ?10, ?10)",
            params![
                job_id,
                input.catalog_path,
                input.catalog_id,
                input.host_id,
                input.op_type,
                input.op_group_id,
                input.args_json,
                input.priority.as_str(),
                input.resume_policy.as_str(),
                now,
            ],
        )?;
        {
            let mut ins_res = tx.prepare_cached(
                "INSERT INTO job_resources (job_id, resource_kind, resource_id, lock_mode)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(job_id, resource_kind, resource_id) DO UPDATE SET
                     lock_mode = CASE
                         WHEN excluded.lock_mode = 'exclusive' OR job_resources.lock_mode = 'exclusive'
                         THEN 'exclusive'
                         ELSE 'shared'
                     END",
            )?;
            for r in &input.resources {
                ins_res.execute(params![job_id, r.kind.as_str(), r.id, r.mode.as_str()])?;
            }
        }
        tx.commit()?;
        self.get_job(&job_id)?
            .ok_or_else(|| DbError::InvalidInput(format!("created job '{job_id}' not found")))
    }

    /// Return all active, queued, and auto-requeueable `Paused(Preempted)` jobs for
    /// `(catalog_path, host_id)` in FIFO order (`created_at ASC, job_id ASC`) along with each
    /// job's `latest_attempt_no` captured in the same SQL snapshot and batch-loaded resources.
    ///
    /// Excludes `Paused(User)` rows at the query level so large numbers of user-paused jobs never
    /// cause extra per-tick queries or memory pressure in the dispatcher.
    pub fn list_schedulable_jobs(
        &self,
        catalog_path: &str,
        host_id: &str,
    ) -> DbResult<Vec<SchedulableJob>> {
        let mut stmt = self.conn.prepare(
            "SELECT j.job_id, j.catalog_path, j.catalog_id, j.host_id, j.op_type, j.op_group_id,
                    j.args_json, j.state, j.pause_reason, j.control_request, j.priority, j.resume_policy,
                    j.phase, j.progress_done, j.progress_total, j.progress_unit,
                    j.bytes_done, j.bytes_total, j.rate_bps, j.eta_secs,
                    j.message, j.error_code, j.created_at, j.updated_at, j.started_at, j.finished_at,
                    COALESCE((SELECT MAX(a.attempt_no) FROM job_attempts a WHERE a.job_id = j.job_id), 0) AS latest_attempt_no
             FROM jobs j
             WHERE j.catalog_path = ?1
               AND j.host_id = ?2
               AND (
                   j.state IN ('queued', 'running', 'pausing', 'cancelling', 'recovering')
                   OR (j.state = 'paused' AND j.pause_reason = 'preempted')
               )
             ORDER BY j.created_at ASC, j.job_id ASC",
        )?;
        let rows = stmt.query_map(params![catalog_path, host_id], |r| {
            let job = map_job_row(r)?;
            let latest_attempt_no: i64 = r.get(26)?;
            Ok(SchedulableJob {
                job,
                latest_attempt_no,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        let job_ids: Vec<String> = out.iter().map(|entry| entry.job.job_id.clone()).collect();
        let mut res_map = load_job_resources_batch(&self.conn, &job_ids)?;
        for entry in &mut out {
            if let Some(res) = res_map.remove(&entry.job.job_id) {
                entry.job.resources = res;
            }
        }
        Ok(out)
    }

    /// Re-queue a job that is strictly in `Paused` state with `pause_reason = 'preempted'`,
    /// atomically enforcing `max_queued_jobs` within the job's `(catalog_path, host_id)` scope.
    ///
    /// Returns `Ok(true)` when the job transitioned back to `Queued`, or `Ok(false)` when the
    /// queue is currently full (leaving the job in `Paused(Preempted)`).
    /// Fail Closed: refuses `Paused(User)` and any non-paused state so user-requested pauses are
    /// never auto-resumed by the scheduler.
    pub fn requeue_preempted_job(
        &self,
        job_id: &str,
        max_queued_jobs: usize,
    ) -> DbResult<bool> {
        if max_queued_jobs == 0 {
            return Err(DbError::InvalidInput(
                "max_queued_jobs must be >= 1".into(),
            ));
        }
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(String, String, String, Option<String>)> = tx
            .query_row(
                "SELECT catalog_path, host_id, state, pause_reason FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((catalog_path, host_id, state_raw, pause_raw)) = row else {
            return Err(DbError::InvalidInput(format!("unknown job_id '{job_id}'")));
        };
        let state = JobState::parse(&state_raw)?;
        let pause_reason = match pause_raw {
            Some(s) => Some(PauseReason::parse(&s)?),
            None => None,
        };
        if state != JobState::Paused || pause_reason != Some(PauseReason::Preempted) {
            return Err(DbError::InvalidInput(format!(
                "refusing to auto-requeue job '{job_id}': expected state='paused' and pause_reason='preempted', got state='{}' pause_reason={:?}",
                state.as_str(),
                pause_reason.map(PauseReason::as_str)
            )));
        }
        let queued_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM jobs
             WHERE catalog_path = ?1 AND host_id = ?2 AND state = 'queued'",
            params![catalog_path, host_id],
            |r| r.get(0),
        )?;
        if queued_count.max(0) as usize >= max_queued_jobs {
            return Ok(false);
        }
        Self::apply_state_transition_in_tx(
            &tx,
            job_id,
            JobState::Queued,
            None,
            Some("re-queued after preemption"),
            None,
            now,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Return the latest `attempt_no` recorded for `job_id`, or `0` if no attempt exists yet.
    pub fn latest_attempt_no(&self, job_id: &str) -> DbResult<i64> {
        let n: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(attempt_no), 0) FROM job_attempts WHERE job_id = ?1",
            params![job_id],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// Atomically adopt a `Queued` job at `expected_latest_attempt_no`:
    /// verify state and attempt generation, resolve/persist `op_group_id` (preserving any existing
    /// non-empty value), merge `additional_resources`, close any stale unfinished attempt rows,
    /// transition to `Running`, and insert the new attempt row — all inside one `IMMEDIATE`
    /// transaction after acquiring the attempt's OS lock.
    ///
    /// Returns `(attempt, attempt_guard, effective_op_group_id)`.
    pub fn adopt_queued_attempt(
        &self,
        job_id: &str,
        expected_latest_attempt_no: i64,
        pid: u32,
        lock_dir: &SafetyLockDir,
        candidate_op_group_id: Option<&str>,
        additional_resources: &[JobResourceSpec],
    ) -> DbResult<(JobAttempt, SafetyLockGuard, Option<String>)> {
        let now = now_utc_ns()?;
        let attempt_id = Uuid::now_v7().to_string();
        let worker_token = Uuid::now_v7().to_string();
        let candidate_gid = candidate_op_group_id
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // Acquire the attempt OS lock before publishing the live state to jobs.db.
        let guard = lock_dir
            .try_acquire(&LockRequest::new().with_attempt(&attempt_id))
            .map_err(|e| {
                DbError::InvalidInput(format!(
                    "failed to acquire attempt lock for '{attempt_id}': {e}"
                ))
            })?;

        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT state, op_group_id FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((current_raw, existing_gid_raw)) = row else {
            return Err(DbError::InvalidInput(format!("unknown job_id '{job_id}'")));
        };
        let state = JobState::parse(&current_raw)?;
        if state != JobState::Queued {
            return Err(DbError::InvalidInput(format!(
                "refusing to adopt job '{job_id}': expected state 'queued', got '{}'",
                state.as_str()
            )));
        }

        let latest_no: i64 = tx.query_row(
            "SELECT COALESCE(MAX(attempt_no), 0) FROM job_attempts WHERE job_id = ?1",
            params![job_id],
            |r| r.get(0),
        )?;
        if latest_no != expected_latest_attempt_no {
            return Err(DbError::InvalidInput(format!(
                "refusing to adopt job '{job_id}': attempt generation changed (expected {expected_latest_attempt_no}, got {latest_no})"
            )));
        }

        let effective_op_group_id: Option<String> = existing_gid_raw
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| candidate_gid.map(str::to_string));

        if !additional_resources.is_empty() {
            let mut ins_res = tx.prepare_cached(
                "INSERT INTO job_resources (job_id, resource_kind, resource_id, lock_mode)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(job_id, resource_kind, resource_id) DO UPDATE SET
                     lock_mode = CASE
                         WHEN excluded.lock_mode = 'exclusive' OR job_resources.lock_mode = 'exclusive'
                         THEN 'exclusive'
                         ELSE 'shared'
                     END",
            )?;
            for r in additional_resources {
                ins_res.execute(params![job_id, r.kind.as_str(), r.id, r.mode.as_str()])?;
            }
        }

        // Close any stale unfinished prior attempt rows before inserting the new attempt.
        tx.execute(
            "UPDATE job_attempts
             SET finished_at = ?1,
                 heartbeat_at = ?1,
                 error_message = COALESCE(error_message, 'superseded by newer attempt')
             WHERE job_id = ?2 AND finished_at IS NULL",
            params![now, job_id],
        )?;

        let next_no = latest_no + 1;
        tx.execute(
            "UPDATE jobs
             SET state = 'running',
                 pause_reason = NULL,
                 control_request = 'none',
                 op_group_id = ?1,
                 started_at = COALESCE(started_at, ?2),
                 updated_at = ?2
             WHERE job_id = ?3",
            params![effective_op_group_id, now, job_id],
        )?;
        tx.execute(
            "INSERT INTO job_attempts (
                attempt_id, job_id, attempt_no, worker_token, pid, started_at, heartbeat_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![attempt_id, job_id, next_no, worker_token, pid as i64, now],
        )?;
        tx.commit()?;

        Ok((
            JobAttempt {
                attempt_id,
                job_id: job_id.to_string(),
                attempt_no: next_no,
                worker_token,
                pid,
                started_at: now,
                heartbeat_at: now,
                finished_at: None,
                exit_code: None,
                error_message: None,
            },
            guard,
            effective_op_group_id,
        ))
    }

    /// Persist `op_group_id` on `job_id` only if it is currently `NULL` or blank, and return the
    /// actual persisted `op_group_id` value from inside the same `IMMEDIATE` transaction.
    pub fn set_op_group_id_if_null(&self, job_id: &str, op_group_id: &str) -> DbResult<String> {
        let trimmed = op_group_id.trim();
        if trimmed.is_empty() {
            return Err(DbError::InvalidInput("op_group_id must not be empty".into()));
        }
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE jobs
             SET op_group_id = CASE
                     WHEN op_group_id IS NULL OR TRIM(op_group_id) = '' THEN ?1
                     ELSE op_group_id
                 END,
                 updated_at = ?2
             WHERE job_id = ?3",
            params![trimmed, now, job_id],
        )?;
        if updated == 0 {
            return Err(DbError::InvalidInput(format!("unknown job_id '{job_id}'")));
        }
        let persisted: String = tx.query_row(
            "SELECT op_group_id FROM jobs WHERE job_id = ?1",
            params![job_id],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(persisted)
    }

    /// Conditionally transition `job_id` from `Queued` to `Blocked` only if it is still `Queued`
    /// and its latest `attempt_no` matches `expected_latest_attempt_no`.
    ///
    /// Returns `Ok(true)` if the row was updated, or `Ok(false)` if another worker/dispatcher
    /// already changed the job state or attempt generation.
    pub fn block_queued_job_if_unchanged(
        &self,
        job_id: &str,
        expected_latest_attempt_no: i64,
        message: &str,
        error_code: Option<&str>,
    ) -> DbResult<bool> {
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let state_raw: Option<String> = tx
            .query_row(
                "SELECT state FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(state_raw) = state_raw else {
            return Ok(false);
        };
        if JobState::parse(&state_raw)? != JobState::Queued {
            return Ok(false);
        }
        let latest_no: i64 = tx.query_row(
            "SELECT COALESCE(MAX(attempt_no), 0) FROM job_attempts WHERE job_id = ?1",
            params![job_id],
            |r| r.get(0),
        )?;
        if latest_no != expected_latest_attempt_no {
            return Ok(false);
        }
        Self::apply_state_transition_in_tx(
            &tx,
            job_id,
            JobState::Blocked,
            None,
            Some(message),
            error_code,
            now,
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Conditionally transition `job_id` from `Paused(Preempted)` to `Blocked` when pre-check
    /// fails before auto-requeueing, only if it is still `Paused(Preempted)` and its latest
    /// `attempt_no` matches `expected_latest_attempt_no`.
    ///
    /// Never touches `Paused(User)` or live worker states.
    pub fn block_preempted_job_if_unchanged(
        &self,
        job_id: &str,
        expected_latest_attempt_no: i64,
        message: &str,
        error_code: Option<&str>,
    ) -> DbResult<bool> {
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT state, pause_reason FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((state_raw, pause_raw)) = row else {
            return Ok(false);
        };
        let state = JobState::parse(&state_raw)?;
        let pause_reason = match pause_raw {
            Some(s) => Some(PauseReason::parse(&s)?),
            None => None,
        };
        if state != JobState::Paused || pause_reason != Some(PauseReason::Preempted) {
            return Ok(false);
        }
        let latest_no: i64 = tx.query_row(
            "SELECT COALESCE(MAX(attempt_no), 0) FROM job_attempts WHERE job_id = ?1",
            params![job_id],
            |r| r.get(0),
        )?;
        if latest_no != expected_latest_attempt_no {
            return Ok(false);
        }
        tx.execute(
            "UPDATE jobs
             SET state = 'blocked',
                 pause_reason = NULL,
                 control_request = 'none',
                 message = ?1,
                 error_code = ?2,
                 updated_at = ?3
             WHERE job_id = ?4",
            params![message, error_code, now, job_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Purge old `Completed` / `Cancelled` jobs older than `older_than_ns`, always retaining
    /// at least `keep_recent` most recently finished jobs within the given scope
    /// (`Some(catalog_path)` for a single catalog, or `None` for the entire ledger).
    /// Never purges `Failed` or `Blocked` jobs.
    pub fn purge_finished_jobs(
        &self,
        catalog_path: Option<&str>,
        older_than_ns: i64,
        keep_recent: usize,
    ) -> DbResult<u64> {
        let deleted = match catalog_path {
            Some(cp) => self.conn.execute(
                "DELETE FROM jobs
                 WHERE catalog_path = ?1
                   AND state IN ('completed', 'cancelled')
                   AND finished_at IS NOT NULL
                   AND finished_at < ?2
                   AND job_id NOT IN (
                       SELECT job_id FROM jobs
                       WHERE catalog_path = ?1
                         AND state IN ('completed', 'cancelled')
                         AND finished_at IS NOT NULL
                       ORDER BY finished_at DESC, job_id DESC
                       LIMIT ?3
                   )",
                params![cp, older_than_ns, keep_recent as i64],
            )?,
            None => self.conn.execute(
                "DELETE FROM jobs
                 WHERE state IN ('completed', 'cancelled')
                   AND finished_at IS NOT NULL
                   AND finished_at < ?1
                   AND job_id NOT IN (
                       SELECT job_id FROM jobs
                       WHERE state IN ('completed', 'cancelled')
                         AND finished_at IS NOT NULL
                       ORDER BY finished_at DESC, job_id DESC
                       LIMIT ?2
                   )",
                params![older_than_ns, keep_recent as i64],
            )?,
        };
        Ok(deleted as u64)
    }

    /// Fetch states for a batch of `job_id`s in chunked read-only queries.
    pub fn get_job_states_batch(&self, job_ids: &[String]) -> DbResult<HashMap<String, JobState>> {
        let mut out = HashMap::new();
        if job_ids.is_empty() {
            return Ok(out);
        }
        for chunk in job_ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!("SELECT job_id, state FROM jobs WHERE job_id IN ({placeholders})");
            let binds: Vec<rusqlite::types::Value> = chunk.iter().cloned().map(Into::into).collect();
            let mut stmt = self.conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (jid, raw) = row?;
                out.insert(jid, JobState::parse(&raw)?);
            }
        }
        Ok(out)
    }

    /// List persisted schedule run states for `(catalog_path, host_id)`.
    /// Returns an empty list cleanly if inspecting an unmigrated read-only v1 `jobs.db`.
    pub fn list_schedule_runs(
        &self,
        catalog_path: &str,
        host_id: &str,
    ) -> DbResult<Vec<ScheduleRunRecord>> {
        let uv: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if uv < 2 {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "SELECT catalog_path, host_id, task_id, last_triggered_at, last_job_id,
                    last_outcome, consecutive_failures, coalesced_missed, updated_at
             FROM schedule_runs
             WHERE catalog_path = ?1 AND host_id = ?2
             ORDER BY task_id ASC",
        )?;
        let rows = stmt.query_map(params![catalog_path, host_id], |r| {
            Ok(ScheduleRunRecord {
                catalog_path: r.get(0)?,
                host_id: r.get(1)?,
                task_id: r.get(2)?,
                last_triggered_at: r.get(3)?,
                last_job_id: r.get(4)?,
                last_outcome: r.get(5)?,
                consecutive_failures: r.get::<_, i64>(6)?.max(0) as u32,
                coalesced_missed: i64_to_u64(r.get(7)?),
                updated_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Reset `consecutive_failures` to 0 for a scheduled task so auto-triggering can resume.
    /// Returns `true` if a matching `schedule_runs` row existed.
    pub fn reset_schedule_failures(
        &self,
        catalog_path: &str,
        host_id: &str,
        task_id: &str,
    ) -> DbResult<bool> {
        let now = now_utc_ns()?;
        let updated = self.conn.execute(
            "UPDATE schedule_runs
             SET consecutive_failures = 0, updated_at = ?4
             WHERE catalog_path = ?1 AND host_id = ?2 AND task_id = ?3",
            params![catalog_path, host_id, task_id, now],
        )?;
        Ok(updated > 0)
    }

    /// Atomically reconcile `last_outcome` and `consecutive_failures` for a scheduled task's
    /// previous job without ever inserting a new job or advancing `last_triggered_at`.
    pub fn reconcile_scheduled_task(
        &self,
        catalog_path: &str,
        host_id: &str,
        task_id: &str,
        now_ns: i64,
    ) -> DbResult<()> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let existing: Option<(Option<String>, Option<String>, i64)> = tx
            .query_row(
                "SELECT last_job_id, last_outcome, consecutive_failures
                 FROM schedule_runs
                 WHERE catalog_path = ?1 AND host_id = ?2 AND task_id = ?3",
                params![catalog_path, host_id, task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((Some(prev_job_id), mut last_outcome, cf_raw)) = existing else {
            return Ok(());
        };
        let mut consecutive_failures = cf_raw.max(0) as u32;
        let prev_state_raw: Option<String> = tx
            .query_row(
                "SELECT state FROM jobs WHERE job_id = ?1",
                params![prev_job_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(raw) = prev_state_raw {
            let state = JobState::parse(&raw)?;
            if !matches!(
                state,
                JobState::Queued
                    | JobState::Running
                    | JobState::Pausing
                    | JobState::Paused
                    | JobState::Cancelling
                    | JobState::Recovering
            ) {
                let is_finalized = matches!(
                    last_outcome.as_deref(),
                    Some("completed" | "failed" | "cancelled")
                );
                if !is_finalized {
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
                        tx.execute(
                            "UPDATE schedule_runs
                             SET last_outcome = ?4, consecutive_failures = ?5, updated_at = ?6
                             WHERE catalog_path = ?1 AND host_id = ?2 AND task_id = ?3",
                            params![
                                catalog_path,
                                host_id,
                                task_id,
                                last_outcome,
                                i64::from(consecutive_failures),
                                now_ns
                            ],
                        )?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically evaluate and (when due and eligible) enqueue a single run of a periodic task.
    ///
    /// Guarantees:
    /// - Overlap prevention: if the task's previous job is still active, returns `SkippedActive`.
    /// - Idempotent outcome reconciliation: increments `consecutive_failures` once per `Failed`
    ///   run, resets to 0 on `Completed`, and leaves unchanged on `Blocked`/`Cancelled`/`Interrupted`.
    /// - Consecutive failure halt: returns `SkippedMaxFailures` once `consecutive_failures >= max`.
    /// - Offline/sleep coalescing: multiple missed intervals produce **at most 1** queued job,
    ///   recording the skipped count in `coalesced_missed`.
    /// - Backpressure: respects `max_queued_jobs` without advancing `last_triggered_at`.
    pub fn try_trigger_scheduled_task(
        &self,
        input: &ScheduleTriggerInput,
    ) -> DbResult<ScheduleTriggerOutcome> {
        if input.task_id.trim().is_empty() {
            return Err(DbError::InvalidInput("task_id must not be empty".into()));
        }
        if input.every_ns <= 0 {
            return Err(DbError::InvalidInput("every_ns must be > 0".into()));
        }
        if input.max_consecutive_failures == 0 {
            return Err(DbError::InvalidInput(
                "max_consecutive_failures must be >= 1".into(),
            ));
        }
        if input.max_queued_jobs == 0 {
            return Err(DbError::InvalidInput("max_queued_jobs must be >= 1".into()));
        }
        if !input
            .job
            .catalog_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Err(DbError::InvalidInput(
                "scheduled job requires a non-empty catalog_id".into(),
            ));
        }

        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        struct ExistingScheduleRow {
            last_triggered_at: Option<i64>,
            last_job_id: Option<String>,
            last_outcome: Option<String>,
            consecutive_failures: i64,
        }
        let existing: Option<ExistingScheduleRow> = tx
            .query_row(
                "SELECT last_triggered_at, last_job_id, last_outcome, consecutive_failures
                 FROM schedule_runs
                 WHERE catalog_path = ?1 AND host_id = ?2 AND task_id = ?3",
                params![input.job.catalog_path, input.job.host_id, input.task_id],
                |r| {
                    Ok(ExistingScheduleRow {
                        last_triggered_at: r.get(0)?,
                        last_job_id: r.get(1)?,
                        last_outcome: r.get(2)?,
                        consecutive_failures: r.get(3)?,
                    })
                },
            )
            .optional()?;

        let (last_triggered_at, last_job_id, mut last_outcome, mut consecutive_failures) =
            match existing {
                Some(row) => (
                    row.last_triggered_at,
                    row.last_job_id,
                    row.last_outcome,
                    row.consecutive_failures.max(0) as u32,
                ),
                None => (None, None, None, 0u32),
            };

        let mut prev_resumable_job_id: Option<String> = None;
        if let Some(ref prev_job_id) = last_job_id {
            let prev_state_raw: Option<String> = tx
                .query_row(
                    "SELECT state FROM jobs WHERE job_id = ?1",
                    params![prev_job_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = prev_state_raw {
                let state = JobState::parse(&raw)?;
                if matches!(
                    state,
                    JobState::Queued
                        | JobState::Running
                        | JobState::Pausing
                        | JobState::Paused
                        | JobState::Cancelling
                        | JobState::Recovering
                ) {
                    return Ok(ScheduleTriggerOutcome::SkippedActive {
                        job_id: prev_job_id.clone(),
                    });
                }
                let is_finalized = matches!(
                    last_outcome.as_deref(),
                    Some("completed" | "failed" | "cancelled")
                );
                if matches!(state, JobState::Blocked | JobState::Interrupted) {
                    prev_resumable_job_id = Some(prev_job_id.clone());
                }
                if !is_finalized {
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
                        tx.execute(
                            "UPDATE schedule_runs
                             SET last_outcome = ?4, consecutive_failures = ?5, updated_at = ?6
                             WHERE catalog_path = ?1 AND host_id = ?2 AND task_id = ?3",
                            params![
                                input.job.catalog_path,
                                input.job.host_id,
                                input.task_id,
                                last_outcome,
                                i64::from(consecutive_failures),
                                input.now_ns
                            ],
                        )?;
                    }
                }
            }
        }

        if consecutive_failures >= input.max_consecutive_failures {
            tx.commit()?;
            return Ok(ScheduleTriggerOutcome::SkippedMaxFailures {
                consecutive_failures,
            });
        }

        let coalesced_missed = if let Some(prev_ts) = last_triggered_at {
            let elapsed = input.now_ns.saturating_sub(prev_ts);
            if elapsed < input.every_ns {
                tx.commit()?;
                return Ok(ScheduleTriggerOutcome::NotDue {
                    next_due_at: prev_ts.saturating_add(input.every_ns),
                });
            }
            ((elapsed / input.every_ns) as u64).saturating_sub(1)
        } else {
            0
        };

        let queued_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM jobs
             WHERE catalog_path = ?1 AND host_id = ?2 AND state = 'queued'",
            params![input.job.catalog_path, input.job.host_id],
            |r| r.get(0),
        )?;
        let queued_usize = queued_count.max(0) as usize;
        if queued_usize >= input.max_queued_jobs {
            tx.commit()?;
            return Ok(ScheduleTriggerOutcome::SkippedQueueFull {
                queued_count: queued_usize,
                max_queued_jobs: input.max_queued_jobs,
            });
        }

        let job_id = Uuid::now_v7().to_string();
        // If the previous run is still sitting in a resumable state (`blocked` / `interrupted`)
        // and we are now replacing it with a newer scheduled run, cancel it atomically so a later
        // manual resume cannot create an overlapping execution.
        if let Some(ref old_id) = prev_resumable_job_id {
            let msg = format!("superseded by newer scheduled run {job_id}");
            tx.execute(
                "UPDATE jobs
                 SET state = 'cancelled',
                     control_request = 'none',
                     message = ?2,
                     error_code = 'SUPERSEDED_BY_SCHEDULE',
                     updated_at = ?3,
                     finished_at = ?3
                 WHERE job_id = ?1 AND state IN ('blocked', 'interrupted')",
                params![old_id, msg, input.now_ns],
            )?;
        }
        tx.execute(
            "INSERT INTO jobs (
                job_id, catalog_path, catalog_id, host_id, op_type, op_group_id,
                args_json, state, pause_reason, control_request, priority, resume_policy,
                progress_done, bytes_done, created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, 'queued', NULL, 'none', ?8, ?9,
                0, 0, ?10, ?10
             )",
            params![
                job_id,
                input.job.catalog_path,
                input.job.catalog_id,
                input.job.host_id,
                input.job.op_type,
                input.job.op_group_id,
                input.job.args_json,
                input.job.priority.as_str(),
                input.job.resume_policy.as_str(),
                input.now_ns,
            ],
        )?;
        for res in &input.job.resources {
            tx.execute(
                "INSERT INTO job_resources (job_id, resource_kind, resource_id, lock_mode)
                 VALUES (?1, ?2, ?3, ?4)",
                params![job_id, res.kind.as_str(), res.id, res.mode.as_str()],
            )?;
        }
        tx.execute(
            "INSERT INTO schedule_runs (
                catalog_path, host_id, task_id, last_triggered_at, last_job_id,
                last_outcome, consecutive_failures, coalesced_missed, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, ?4)
             ON CONFLICT(catalog_path, host_id, task_id) DO UPDATE SET
                last_triggered_at = excluded.last_triggered_at,
                last_job_id = excluded.last_job_id,
                last_outcome = NULL,
                consecutive_failures = excluded.consecutive_failures,
                coalesced_missed = excluded.coalesced_missed,
                updated_at = excluded.updated_at",
            params![
                input.job.catalog_path,
                input.job.host_id,
                input.task_id,
                input.now_ns,
                job_id,
                i64::from(consecutive_failures),
                u64_to_i64(coalesced_missed),
            ],
        )?;
        tx.commit()?;
        Ok(ScheduleTriggerOutcome::Enqueued {
            job_id,
            coalesced_missed,
        })
    }
}

#[cfg(test)]
mod tests;
