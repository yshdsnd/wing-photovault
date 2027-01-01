use super::*;
use tempfile::TempDir;
use wing_photovault_core::config::Config;
use wing_photovault_db::{Database, JobsDatabase};

fn make_test_env() -> (TempDir, Config) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("catalog.db");
    let _db = Database::create_new(&db_path).expect("create catalog db");
    let mut cfg = Config::default();
    cfg.general.db_path = db_path;
    cfg.host.id = "test-host".to_string();
    (dir, cfg)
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
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path).expect("lock dir");

    let (mut session, db) = JobSession::start(
        &cfg,
        make_spec("verify", vec![("hdd1".to_string(), LockMode::Shared)]),
    )
    .expect("start session");
    let job_id = session.job_id().to_string();
    let expected_catalog_id = db.catalog_id().expect("catalog id");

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
    drop(db);
    assert_eq!(session.finish_completed(Some("done")), Some(JobState::Completed));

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
    assert_eq!(job.catalog_id, expected_catalog_id);
    let attempts = jobs_db.list_attempts(&job_id).expect("list attempts");
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].finished_at.is_some());
    assert_eq!(attempts[0].exit_code, Some(0));
}

#[test]
fn start_with_busy_lock_fails_without_creating_jobs_db_row() {
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path).expect("lock dir");
    let _held = lock_dir
        .try_acquire(&LockRequest::new().with_storage("nvme1", LockMode::Exclusive))
        .expect("hold lock");

    let err = JobSession::start(
        &cfg,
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
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);

    // Pause flow
    let (mut pause_session, db) =
        JobSession::start(&cfg, make_spec("scan", vec![])).expect("start");
    let pause_id = pause_session.job_id().to_string();
    let ctrl_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    ctrl_db
        .request_control(&pause_id, ControlRequest::Pause, Some(PauseReason::User))
        .expect("request pause");
    assert_eq!(pause_session.poll_control_now(), ControlRequest::Pause);
    drop(db);
    pause_session.finish_paused(Some("paused cleanly"));
    let paused = ctrl_db.get_job(&pause_id).expect("get").expect("row");
    assert_eq!(paused.state, JobState::Paused);
    assert_eq!(paused.pause_reason, Some(PauseReason::User));
    assert_eq!(paused.control_request, ControlRequest::None);

    // Cancel flow
    let (mut cancel_session, db) =
        JobSession::start(&cfg, make_spec("verify", vec![])).expect("start");
    let cancel_id = cancel_session.job_id().to_string();
    ctrl_db
        .request_control(&cancel_id, ControlRequest::Cancel, None)
        .expect("request cancel");
    assert_eq!(cancel_session.poll_control_now(), ControlRequest::Cancel);
    drop(db);
    cancel_session.finish_cancelled(Some("cancelled cleanly"));
    let cancelled = ctrl_db.get_job(&cancel_id).expect("get").expect("row");
    assert_eq!(cancelled.state, JobState::Cancelled);
    assert_eq!(cancelled.control_request, ControlRequest::None);
}

#[test]
fn pause_poll_then_concurrent_cancel_commits_cancelled_atomically() {
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let (mut session, db) = JobSession::start(&cfg, make_spec("scan", vec![])).expect("start");
    let job_id = session.job_id().to_string();

    let ctrl_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    ctrl_db
        .request_control(&job_id, ControlRequest::Pause, Some(PauseReason::User))
        .expect("request pause");
    assert_eq!(session.poll_control_now(), ControlRequest::Pause);

    // Cancel arrives after Pause was polled and before finish_control executes.
    ctrl_db
        .request_control(&job_id, ControlRequest::Cancel, None)
        .expect("request cancel");

    drop(db);
    assert_eq!(
        session.finish_control(ControlRequest::Pause, Some("paused then cancelled")),
        Some(JobState::Cancelled)
    );

    let job = ctrl_db.get_job(&job_id).expect("get").expect("row");
    assert_eq!(job.state, JobState::Cancelled);
    assert_eq!(job.control_request, ControlRequest::None);
    let attempts = ctrl_db.list_attempts(&job_id).expect("list attempts");
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].finished_at.is_some());
    assert_eq!(attempts[0].exit_code, Some(0));
}

#[test]
fn finish_completed_respects_concurrent_cancel_request() {
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let (session, db) = JobSession::start(&cfg, make_spec("backup", vec![])).expect("start");
    let job_id = session.job_id().to_string();

    let ctrl_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    ctrl_db
        .request_control(&job_id, ControlRequest::Cancel, None)
        .expect("cancel");

    drop(db);
    assert_eq!(
        session.finish_completed(Some("raced with cancel")),
        Some(JobState::Cancelled)
    );
    let job = ctrl_db.get_job(&job_id).expect("get").expect("row");
    assert_eq!(job.state, JobState::Cancelled);
    let attempts = ctrl_db.list_attempts(&job_id).expect("list attempts");
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].finished_at.is_some());
}

#[test]
fn throttled_progress_flushes_latest_update_on_finish() {
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let (mut session, db) = JobSession::start(&cfg, make_spec("scan", vec![])).expect("start");
    let job_id = session.job_id().to_string();

    for i in 1..=10u64 {
        session.report_progress(JobProgressUpdate {
            phase: Some("scanning:ssd1".to_string()),
            progress_done: i,
            progress_total: Some(10),
            progress_unit: Some("files".to_string()),
            bytes_done: i * 100,
            bytes_total: Some(1000),
            rate_bps: None,
            eta_secs: None,
            message: None,
        });
    }

    drop(db);
    session.finish_completed(Some("all scanned"));

    let jobs_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    let job = jobs_db.get_job(&job_id).expect("get").expect("row");
    assert_eq!(job.state, JobState::Completed);
    assert_eq!(job.progress_done, 10);
    assert_eq!(job.bytes_done, 1000);
}

#[test]
fn drop_without_finish_marks_running_job_failed_and_releases_lock() {
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let lock_dir = SafetyLockDir::for_catalog_db(&cfg.general.db_path).expect("lock dir");

    let job_id = {
        let (session, db) = JobSession::start(
            &cfg,
            make_spec("move", vec![("hdd1".to_string(), LockMode::Exclusive)]),
        )
        .expect("start");
        drop(db);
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

#[test]
fn adopt_queued_job_reuses_row_and_rejects_mismatches() {
    let (_dir, cfg) = make_test_env();
    let jobs_path = resolve_jobs_db_path(&cfg);
    let catalog_id = {
        let db = Database::open_read_only(&cfg.general.db_path).expect("open catalog");
        db.catalog_id().expect("catalog id")
    };
    let catalog_path = canonical_catalog_path_string(&cfg.general.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("create jobs db");

    let queued = jobs_db
        .create_job(&NewJobInput {
            catalog_path: catalog_path.clone(),
            catalog_id: catalog_id.clone(),
            host_id: cfg.host.id.clone(),
            op_type: "verify".to_string(),
            op_group_id: Some("adopt-group-1".to_string()),
            args_json: r#"{"schema_version":1,"argv":["verify"]}"#.to_string(),
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Auto,
            resources: JobSessionSpec::declare_resources(LockMode::Shared, vec![]),
        })
        .expect("create queued job");

    // 1. Mismatched op_type fails closed and leaves job Queued.
    set_adopted_job(queued.job_id.clone(), None);
    let mismatch = JobSession::start(&cfg, make_spec("scan", vec![]));
    assert!(mismatch.is_err(), "op_type mismatch must be rejected");
    let after_mismatch = jobs_db.get_job(&queued.job_id).expect("get").expect("row");
    assert_eq!(after_mismatch.state, JobState::Queued);

    // 2. Valid adoption reuses the exact same job_id without creating a duplicate row.
    set_adopted_job(queued.job_id.clone(), Some(vec!["verify".to_string()]));
    let (session, db) = JobSession::start(&cfg, make_spec("verify", vec![])).expect("adopt");
    assert_eq!(session.job_id(), queued.job_id);
    assert_eq!(session.op_group_id(), Some("adopt-group-1"));
    drop(db);
    assert_eq!(
        session.finish_completed(Some("adopted done")),
        Some(JobState::Completed)
    );
    let all_jobs = jobs_db
        .list_jobs(&wing_photovault_db::JobFilter::default())
        .expect("list jobs");
    assert_eq!(all_jobs.len(), 1, "must reuse queued job without duplicating");
    assert_eq!(all_jobs[0].job_id, queued.job_id);
    assert_eq!(all_jobs[0].state, JobState::Completed);

    // 3. Re-adopting a non-Queued (Completed) job fails closed.
    set_adopted_job(queued.job_id.clone(), None);
    assert!(JobSession::start(&cfg, make_spec("verify", vec![])).is_err());
    clear_adopted_job();
}

#[test]
fn sleep_interruptible_cooldown_completes_when_uninterrupted() {
    let mut last_power = Instant::now();
    let res = sleep_interruptible_cooldown(
        Duration::from_millis(50),
        None,
        false,
        &mut last_power,
        Duration::from_secs(10),
        || ControlRequest::None,
        || PowerSourceState::AcOnline,
    );
    assert_eq!(res, CooldownInterrupt::Completed);
}

#[test]
fn sleep_interruptible_cooldown_interrupts_on_pause_and_cancel() {
    for req in [ControlRequest::Pause, ControlRequest::Cancel] {
        let mut last_power = Instant::now();
        let mut polls = 0usize;
        let started = Instant::now();
        let res = sleep_interruptible_cooldown(
            Duration::from_secs(30),
            None,
            false,
            &mut last_power,
            Duration::from_secs(10),
            || {
                polls += 1;
                if polls >= 2 {
                    req
                } else {
                    ControlRequest::None
                }
            },
            || PowerSourceState::AcOnline,
        );
        assert_eq!(res, CooldownInterrupt::Control(req));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "control request {req:?} must interrupt 30s cooldown promptly"
        );
    }
}

#[test]
fn sleep_interruptible_cooldown_interrupts_on_deadline() {
    let mut last_power = Instant::now();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(120);
    let res = sleep_interruptible_cooldown(
        Duration::from_secs(30),
        Some(deadline),
        false,
        &mut last_power,
        Duration::from_secs(10),
        || ControlRequest::None,
        || PowerSourceState::AcOnline,
    );
    assert_eq!(res, CooldownInterrupt::DeadlineReached);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "deadline must interrupt 30s cooldown promptly"
    );
}

#[test]
fn sleep_interruptible_cooldown_interrupts_on_power_loss() {
    let mut last_power = Instant::now() - Duration::from_secs(20);
    let mut checks = 0usize;
    let started = Instant::now();
    let res = sleep_interruptible_cooldown(
        Duration::from_secs(30),
        None,
        true,
        &mut last_power,
        Duration::from_millis(100),
        || ControlRequest::None,
        || {
            checks += 1;
            if checks >= 2 {
                PowerSourceState::OnBattery
            } else {
                PowerSourceState::AcOnline
            }
        },
    );
    match res {
        CooldownInterrupt::PowerGateFailed(code, _) => assert_eq!(code, "ON_BATTERY"),
        other => panic!("expected PowerGateFailed(ON_BATTERY), got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "AC power loss must interrupt 30s cooldown promptly"
    );
}

#[test]
fn sleep_interruptible_cooldown_rechecks_power_before_resuming() {
    let mut last_power = Instant::now();
    let res = sleep_interruptible_cooldown(
        Duration::from_millis(50),
        None,
        true,
        &mut last_power,
        Duration::from_secs(10),
        || ControlRequest::None,
        || PowerSourceState::OnBattery,
    );
    match res {
        CooldownInterrupt::PowerGateFailed(code, _) => assert_eq!(code, "ON_BATTERY"),
        other => panic!("expected PowerGateFailed(ON_BATTERY) on resume check, got {other:?}"),
    }
}
