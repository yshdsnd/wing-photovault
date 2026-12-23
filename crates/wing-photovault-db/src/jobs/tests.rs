use super::*;
use crate::Database;
use tempfile::tempdir;
use wing_photovault_core::safety_lock::{LockMode, LockRequest, SafetyLockDir};

fn sample_job_input(catalog_path: &Path, catalog_id: Option<String>) -> NewJobInput {
    NewJobInput {
        catalog_path: catalog_path.to_string_lossy().into_owned(),
        catalog_id,
        host_id: "host-win".into(),
        op_type: "verify".into(),
        op_group_id: Some("verify-123".into()),
        args_json: r#"["verify","hdd_archive"]"#.into(),
        priority: JobPriority::Low,
        resume_policy: ResumePolicy::Auto,
        resources: vec![
            JobResourceSpec {
                kind: ResourceKind::Catalog,
                id: "catalog".into(),
                mode: LockMode::Shared,
            },
            JobResourceSpec {
                kind: ResourceKind::Storage,
                id: "hdd_archive".into(),
                mode: LockMode::Shared,
            },
        ],
    }
}

#[test]
fn catalog_id_is_persisted_on_create_and_ensure() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let db = Database::create_new(&db_path).unwrap();

    let id1 = db.catalog_id().unwrap().expect("create_new sets catalog_id");
    assert!(!id1.is_empty());
    let id2 = db.ensure_catalog_id().unwrap();
    assert_eq!(id1, id2);

    // Simulate a legacy v11 catalog without catalog_id row.
    db.conn
        .execute("DELETE FROM catalog_meta WHERE key = 'catalog_id'", [])
        .unwrap();
    assert_eq!(db.catalog_id().unwrap(), None);
    let regenerated = db.ensure_catalog_id().unwrap();
    assert_ne!(regenerated, id1);
    assert_eq!(db.catalog_id().unwrap().as_deref(), Some(regenerated.as_str()));
}

#[test]
fn jobs_db_refuses_catalog_db_schema() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let _cat = Database::create_new(&cat_path).unwrap();

    let err = JobsDatabase::open_or_create(&cat_path).err().unwrap();
    assert!(matches!(err, DbError::UnsupportedSchema(_)));
}

#[test]
fn state_transitions_and_pause_reason_are_enforced() {
    let dir = tempdir().unwrap();
    let jobs_path = dir.path().join("jobs.db");
    let jdb = JobsDatabase::open_or_create(&jobs_path).unwrap();

    let job = jdb
        .create_job(&sample_job_input(&dir.path().join("catalog.db"), None))
        .unwrap();
    assert_eq!(job.state, JobState::Queued);
    assert_eq!(job.resources.len(), 2);

    // Illegal: Queued -> Completed directly.
    assert!(jdb
        .transition_state(&job.job_id, JobState::Completed, None, None, None)
        .is_err());

    let att = jdb.start_attempt(&job.job_id, 4242).unwrap();
    assert_eq!(att.attempt_no, 1);

    // Pause request moves Running -> Pausing.
    let st = jdb
        .request_control(&job.job_id, ControlRequest::Pause, Some(PauseReason::Preempted))
        .unwrap();
    assert_eq!(st, JobState::Pausing);
    assert_eq!(
        jdb.read_control_request(&job.job_id).unwrap(),
        ControlRequest::Pause
    );

    // Paused without pause_reason is rejected.
    assert!(jdb
        .transition_state(&job.job_id, JobState::Paused, None, None, None)
        .is_err());

    // Paused with explicit reason succeeds and clears control_request.
    jdb.transition_state(
        &job.job_id,
        JobState::Paused,
        Some(PauseReason::Preempted),
        Some("preempted by import"),
        None,
    )
    .unwrap();
    let paused = jdb.get_job(&job.job_id).unwrap().unwrap();
    assert_eq!(paused.state, JobState::Paused);
    assert_eq!(paused.pause_reason, Some(PauseReason::Preempted));
    assert_eq!(paused.control_request, ControlRequest::None);

    // Re-queue and complete on attempt 2.
    jdb.transition_state(&job.job_id, JobState::Queued, None, None, None)
        .unwrap();
    let att2 = jdb.start_attempt(&job.job_id, 4243).unwrap();
    assert_eq!(att2.attempt_no, 2);

    // Stale attempt 1 progress update is rejected after finish_attempt.
    jdb.finish_attempt(&att.attempt_id, Some(0), None).unwrap();
    assert!(jdb
        .update_progress(
            &job.job_id,
            &att.attempt_id,
            &JobProgressUpdate {
                progress_done: 10,
                ..Default::default()
            }
        )
        .is_err());

    // Active attempt 2 update succeeds.
    jdb.update_progress(
        &job.job_id,
        &att2.attempt_id,
        &JobProgressUpdate {
            phase: Some("hashing".into()),
            progress_done: 50,
            progress_total: Some(100),
            progress_unit: Some("files".into()),
            bytes_done: 1024,
            bytes_total: Some(2048),
            rate_bps: Some(512),
            eta_secs: Some(2),
            message: Some("halfway".into()),
        },
    )
    .unwrap();

    jdb.transition_state(&job.job_id, JobState::Completed, None, Some("done"), None)
        .unwrap();
    jdb.finish_attempt(&att2.attempt_id, Some(0), None).unwrap();

    // Terminal state refuses further transitions.
    assert!(jdb
        .transition_state(&job.job_id, JobState::Queued, None, None, None)
        .is_err());
    assert_eq!(jdb.list_attempts(&job.job_id).unwrap().len(), 2);
}

#[test]
fn detect_interrupted_jobs_uses_attempt_os_lock() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&JobsDatabase::default_path_for_catalog(&cat_path))
        .unwrap();

    let alive_job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let dead_job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();

    let alive_att = jdb.start_attempt(&alive_job.job_id, 1001).unwrap();
    let _dead_att = jdb.start_attempt(&dead_job.job_id, 1002).unwrap();

    // Hold OS lock only for alive_att.
    let _guard = lock_dir
        .try_acquire(&LockRequest::new().with_attempt(&alive_att.attempt_id))
        .unwrap();

    let found = jdb.detect_interrupted_jobs(&lock_dir).unwrap();
    assert_eq!(found, vec![dead_job.job_id.clone()]);

    assert_eq!(
        jdb.get_job(&alive_job.job_id).unwrap().unwrap().state,
        JobState::Running
    );
    assert_eq!(
        jdb.get_job(&dead_job.job_id).unwrap().unwrap().state,
        JobState::Interrupted
    );

    // Interrupted -> Recovering -> Blocked -> Queued works per ADR 0013.
    jdb.transition_state(&dead_job.job_id, JobState::Recovering, None, None, None)
        .unwrap();
    jdb.transition_state(
        &dead_job.job_id,
        JobState::Blocked,
        None,
        Some("storage offline"),
        Some("STORAGE_OFFLINE"),
    )
    .unwrap();
    jdb.transition_state(&dead_job.job_id, JobState::Queued, None, None, None)
        .unwrap();
}

#[test]
fn purge_finished_jobs_keeps_recent_and_preserves_failed_and_blocked() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();

    let mut completed_ids = Vec::new();
    for _ in 0..3 {
        let job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
        jdb.start_attempt(&job.job_id, 10).unwrap();
        jdb.transition_state(&job.job_id, JobState::Completed, None, None, None)
            .unwrap();
        completed_ids.push(job.job_id);
    }

    let failed = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    jdb.start_attempt(&failed.job_id, 11).unwrap();
    jdb.transition_state(&failed.job_id, JobState::Failed, None, None, Some("ERR"))
        .unwrap();

    let blocked = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    jdb.transition_state(&blocked.job_id, JobState::Blocked, None, None, None)
        .unwrap();

    // Purge everything finished before i64::MAX, keeping 1 most recent completed job.
    let purged = jdb.purge_finished_jobs(i64::MAX, 1).unwrap();
    assert_eq!(purged, 2);

    let remaining = jdb.list_jobs(&JobFilter::default()).unwrap();
    assert_eq!(remaining.len(), 3); // 1 completed + 1 failed + 1 blocked
    assert!(jdb.get_job(&failed.job_id).unwrap().is_some());
    assert!(jdb.get_job(&blocked.job_id).unwrap().is_some());
}

#[test]
fn abnormal_state_transitions_and_read_only_open_follow_adr_0013() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let jobs_path = dir.path().join("jobs.db");
    let jdb = JobsDatabase::open_or_create(&jobs_path).unwrap();

    // Pausing -> Completed (race between pause request and completion)
    let j1 = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    jdb.start_attempt(&j1.job_id, 100).unwrap();
    assert_eq!(
        jdb.request_control(&j1.job_id, ControlRequest::Pause, Some(PauseReason::User))
            .unwrap(),
        JobState::Pausing
    );
    jdb.transition_state(&j1.job_id, JobState::Completed, None, Some("finished before pause"), None)
        .unwrap();

    // Pausing -> Cancelling -> Interrupted -> Recovering -> Interrupted
    let j2 = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    jdb.start_attempt(&j2.job_id, 101).unwrap();
    jdb.request_control(&j2.job_id, ControlRequest::Pause, Some(PauseReason::User))
        .unwrap();
    assert_eq!(
        jdb.request_control(&j2.job_id, ControlRequest::Cancel, None)
            .unwrap(),
        JobState::Cancelling
    );
    jdb.transition_state(&j2.job_id, JobState::Interrupted, None, None, None)
        .unwrap();
    jdb.transition_state(&j2.job_id, JobState::Recovering, None, None, None)
        .unwrap();
    jdb.transition_state(&j2.job_id, JobState::Interrupted, None, None, None)
        .unwrap();

    // Running -> Blocked -> Cancelled
    let j3 = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    jdb.start_attempt(&j3.job_id, 102).unwrap();
    jdb.transition_state(&j3.job_id, JobState::Blocked, None, Some("disconnected"), None)
        .unwrap();
    assert_eq!(
        jdb.request_control(&j3.job_id, ControlRequest::Cancel, None)
            .unwrap(),
        JobState::Cancelled
    );

    // Read-only connection can inspect jobs without mutating.
    let ro = JobsDatabase::open_read_only(&jobs_path).unwrap();
    let all = ro.list_jobs(&JobFilter::default()).unwrap();
    assert_eq!(all.len(), 3);
}
