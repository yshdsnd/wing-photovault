-- Phase 6-1a dedicated job ledger schema (v1). Separate from Catalog DB (Schema v11).
PRAGMA foreign_keys = ON;
BEGIN;
PRAGMA user_version = 1;

CREATE TABLE schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at INTEGER NOT NULL
) STRICT;

CREATE TABLE jobs (
    job_id TEXT PRIMARY KEY CHECK(length(job_id) > 0),
    catalog_path TEXT NOT NULL CHECK(length(catalog_path) > 0),
    catalog_id TEXT,
    host_id TEXT NOT NULL CHECK(length(host_id) > 0),
    op_type TEXT NOT NULL CHECK(length(op_type) > 0),
    op_group_id TEXT,
    args_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN (
        'queued', 'running', 'pausing', 'paused', 'cancelling',
        'cancelled', 'interrupted', 'recovering', 'blocked', 'completed', 'failed'
    )),
    pause_reason TEXT CHECK(pause_reason IS NULL OR pause_reason IN ('user', 'preempted')),
    control_request TEXT NOT NULL DEFAULT 'none'
        CHECK(control_request IN ('none', 'pause', 'cancel')),
    priority TEXT NOT NULL DEFAULT 'normal'
        CHECK(priority IN ('high', 'normal', 'low')),
    resume_policy TEXT NOT NULL DEFAULT 'manual'
        CHECK(resume_policy IN ('auto', 'manual')),
    phase TEXT,
    progress_done INTEGER NOT NULL DEFAULT 0,
    progress_total INTEGER,
    progress_unit TEXT,
    bytes_done INTEGER NOT NULL DEFAULT 0,
    bytes_total INTEGER,
    rate_bps INTEGER,
    eta_secs INTEGER,
    message TEXT,
    error_code TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER
) STRICT;

CREATE TABLE job_attempts (
    attempt_id TEXT PRIMARY KEY CHECK(length(attempt_id) > 0),
    job_id TEXT NOT NULL REFERENCES jobs(job_id) ON DELETE CASCADE,
    attempt_no INTEGER NOT NULL CHECK(attempt_no >= 1),
    worker_token TEXT NOT NULL CHECK(length(worker_token) > 0),
    pid INTEGER NOT NULL CHECK(pid >= 0),
    started_at INTEGER NOT NULL,
    heartbeat_at INTEGER NOT NULL,
    finished_at INTEGER,
    exit_code INTEGER,
    error_message TEXT,
    UNIQUE(job_id, attempt_no)
) STRICT;

CREATE TABLE job_resources (
    job_id TEXT NOT NULL REFERENCES jobs(job_id) ON DELETE CASCADE,
    resource_kind TEXT NOT NULL CHECK(resource_kind IN ('catalog', 'storage', 'io_group')),
    resource_id TEXT NOT NULL,
    lock_mode TEXT NOT NULL CHECK(lock_mode IN ('shared', 'exclusive')),
    PRIMARY KEY(job_id, resource_kind, resource_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_jobs_updated_id ON jobs(updated_at DESC, job_id DESC);
CREATE INDEX idx_jobs_catalog_updated_id ON jobs(catalog_path, updated_at DESC, job_id DESC);
CREATE INDEX idx_jobs_state_updated ON jobs(state, updated_at DESC, job_id DESC);
CREATE INDEX idx_jobs_catalog_host_state ON jobs(catalog_path, host_id, state);
CREATE INDEX idx_jobs_op_group ON jobs(op_group_id) WHERE op_group_id IS NOT NULL;
CREATE INDEX idx_job_attempts_job ON job_attempts(job_id, attempt_no DESC);

INSERT INTO schema_migrations VALUES (1, 'jobs_v1_initial', unixepoch() * 1000000000);
COMMIT;
