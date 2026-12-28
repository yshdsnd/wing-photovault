use super::*;
use tempfile::TempDir;
use wing_photovault_core::config::Config;
use wing_photovault_db::{Database, JobsDatabase};

fn make_test_env() -> (TempDir, Config, Database) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("catalog.db");
    let db = Database::create_new(&db_path).expect("create catalog db");
    let mut cfg = Config::default();
    cfg.general.db_path = db_path;
    cfg.host.id = "test-host".to_string();
    (dir, cfg, db)
}

fn make_spec(op_type: &str, storages: Vec<(String, LockMode)>) -> JobSessionSpec {
    let declared_resources = JobSessionSpec::declare_resources(LockMode::Shared, storages.clone());
    JobSessionSpec {
        op_type: op_type.to_string(),
        op_group_id: Some(format!("{op_type}-group-1")),
        args_json: "{}".to_string(),
        priority: JobPriority::Normal,
        resume_policy: ResumePolicy::Auto,
        catalog_lock: LockMode::Shared,
        initial_storage_locks: storages,
        declared_resources,
        progress_unit: "files".to_string(),
    }
}

#[test]
fn start_progress_and_finish_completed_releases_locks() {
    let (_dir, cfg, db) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path).expect("lock dir");

    let mut session = JobSession::start(
        &cfg,
        &db,
        make_spec("verify", vec![("hdd1".to_string(), LockMode::Shared)]),
    )
    .expect("start session");
    let job_id = session.job_id().to_string();

    // While active, exclusive lock on hdd1 must fail.
    let busy = lock_dir.try_acquire(&LockRequest::new().with_storage("hdd1", LockMode::Exclusive));
    assert!(busy.is_err(), "exclusive lock on hdd1 should be blocked");

    session.force_report_progress(JobProgressUpdate {
        phase: Some("verifying:hdd1".to_string()),
        progress_done: 5,
        progress_total: Some(10),
        progress_unit: Some("files".to_string()),
        bytes_done: 1024,
        bytes_total: Some(2048),
        rate_bps: Some(512),
        eta_secs: Some(2),
        message: Some("halfway".to_string()),
    });
    session.finish_completed(Some("done"));

    // After finish, exclusive lock succeeds and jobs.db records Completed.
    let _g = lock_dir
        .try_acquire(&LockRequest::new().with_storage("hdd1", LockMode::Exclusive))
        .expect("lock released");
    let jobs_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    let job = jobs_db.get_job(&job_id).expect("get job").expect("job row");
    assert_eq!(job.state, JobState::Completed);
    assert_eq!(job.progress_done, 5);
    assert_eq!(job.progress_total, Some(10));
    assert_eq!(job.bytes_done, 1024);
    assert_eq!(job.catalog_id, db.catalog_id().expect("catalog id"));
    let attempts = jobs_db.list_attempts(&job_id).expect("list attempts");
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].finished_at.is_some());
    assert_eq!(attempts[0].exit_code, Some(0));
}

#[test]
fn start_with_busy_lock_fails_without_creating_jobs_db_row() {
    let (_dir, cfg, db) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path).expect("lock dir");
    let _held = lock_dir
        .try_acquire(&LockRequest::new().with_storage("nvme1", LockMode::Exclusive))
        .expect("hold lock");

    let err = JobSession::start(
        &cfg,
        &db,
        make_spec("import", vec![("nvme1".to_string(), LockMode::Exclusive)]),
    );
    assert!(err.is_err(), "expected lock busy error");
    assert!(
        !jobs_path.exists(),
        "jobs.db must not be created when initial lock acquisition fails"
    );
}

#[test]
fn cooperative_pause_and_cancel_transitions() {
    let (_dir, cfg, db) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);

    // Pause flow
    let mut pause_session = JobSession::start(&cfg, &db, make_spec("scan", vec![])).expect("start");
    let pause_id = pause_session.job_id().to_string();
    let ctrl_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    ctrl_db
        .request_control(&pause_id, ControlRequest::Pause, Some(PauseReason::User))
        .expect("request pause");
    assert_eq!(pause_session.poll_control_now(), ControlRequest::Pause);
    pause_session.finish_paused(Some("paused cleanly"));
    let paused = ctrl_db.get_job(&pause_id).expect("get").expect("row");
    assert_eq!(paused.state, JobState::Paused);
    assert_eq!(paused.pause_reason, Some(PauseReason::User));
    assert_eq!(paused.control_request, ControlRequest::None);

    // Cancel flow
    let mut cancel_session =
        JobSession::start(&cfg, &db, make_spec("verify", vec![])).expect("start");
    let cancel_id = cancel_session.job_id().to_string();
    ctrl_db
        .request_control(&cancel_id, ControlRequest::Cancel, None)
        .expect("request cancel");
    assert_eq!(cancel_session.poll_control_now(), ControlRequest::Cancel);
    cancel_session.finish_cancelled(Some("cancelled cleanly"));
    let cancelled = ctrl_db.get_job(&cancel_id).expect("get").expect("row");
    assert_eq!(cancelled.state, JobState::Cancelled);
    assert_eq!(cancelled.control_request, ControlRequest::None);
}

#[test]
fn finish_completed_respects_concurrent_cancel_request() {
    let (_dir, cfg, db) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let session = JobSession::start(&cfg, &db, make_spec("backup", vec![])).expect("start");
    let job_id = session.job_id().to_string();

    let ctrl_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    ctrl_db
        .request_control(&job_id, ControlRequest::Cancel, None)
        .expect("cancel");

    session.finish_completed(Some("raced with cancel"));
    let job = ctrl_db.get_job(&job_id).expect("get").expect("row");
    assert_eq!(job.state, JobState::Cancelled);
}

#[test]
fn drop_without_finish_marks_running_job_failed_and_releases_lock() {
    let (_dir, cfg, db) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path).expect("lock dir");

    let job_id = {
        let session = JobSession::start(
            &cfg,
            &db,
            make_spec("move", vec![("hdd1".to_string(), LockMode::Exclusive)]),
        )
        .expect("start");
        session.job_id().to_string()
    };

    let _g = lock_dir
        .try_acquire(&LockRequest::new().with_storage("hdd1", LockMode::Exclusive))
        .expect("lock released on drop");
    let jobs_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    let job = jobs_db.get_job(&job_id).expect("get").expect("row");
    assert_eq!(job.state, JobState::Failed);
    assert_eq!(job.error_code.as_deref(), Some("EARLY_EXIT"));
}
