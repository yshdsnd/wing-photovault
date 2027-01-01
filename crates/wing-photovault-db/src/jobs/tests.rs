use super::*;
use crate::Database;
use tempfile::tempdir;
use wing_photovault_core::safety_lock::{LockMode, SafetyLockDir};

fn sample_job_input(catalog_path: &Path, catalog_id: Option<String>) -> NewJobInput {
    sample_job_input_for_host(catalog_path, "host-win", catalog_id)
}

fn sample_job_input_for_host(
    catalog_path: &Path,
    host_id: &str,
    catalog_id: Option<String>,
) -> NewJobInput {
    NewJobInput {
        catalog_path: catalog_path.to_string_lossy().into_owned(),
        catalog_id,
        host_id: host_id.into(),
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
    assert_eq!(
        db.catalog_id().unwrap().as_deref(),
        Some(regenerated.as_str())
    );
}

#[test]
fn jobs_db_refuses_catalog_db_and_preserves_foreign_sqlite_journal_mode() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let _cat = Database::create_new(&cat_path).unwrap();

    let err = JobsDatabase::open_or_create(&cat_path).err().unwrap();
    assert!(matches!(err, DbError::UnsupportedSchema(_)));

    // Create a foreign SQLite DB with journal_mode = delete and ensure open_existing / open_or_create
    // fail closed WITHOUT mutating its journal_mode to WAL.
    let foreign_path = dir.path().join("foreign.db");
    {
        let conn = Connection::open(&foreign_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;
             CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);",
        )
        .unwrap();
    }
    let before_bytes = std::fs::read(&foreign_path).unwrap();

    assert!(matches!(
        JobsDatabase::open_existing(&foreign_path),
        Err(DbError::UnsupportedSchema(_))
    ));
    assert!(matches!(
        JobsDatabase::open_or_create(&foreign_path),
        Err(DbError::UnsupportedSchema(_))
    ));

    let after_bytes = std::fs::read(&foreign_path).unwrap();
    assert_eq!(before_bytes, after_bytes);
    let mode: String = Connection::open(&foreign_path)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "delete");
}

#[test]
fn state_transitions_and_pause_reason_are_enforced() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = dir.path().join("jobs.db");
    let jdb = JobsDatabase::open_or_create(&jobs_path).unwrap();

    let job = jdb
        .create_job(&sample_job_input(&cat_path, None))
        .unwrap();
    assert_eq!(job.state, JobState::Queued);
    assert_eq!(job.resources.len(), 2);

    // Illegal: Queued -> Completed directly.
    assert!(jdb
        .transition_state(&job.job_id, JobState::Completed, None, None, None)
        .is_err());

    let (att, guard1) = jdb.start_attempt(&job.job_id, 4242, &lock_dir).unwrap();
    assert_eq!(att.attempt_no, 1);

    // Pause request moves Running -> Pausing.
    let st = jdb
        .request_control(
            &job.job_id,
            ControlRequest::Pause,
            Some(PauseReason::Preempted),
        )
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

    // Paused with explicit reason succeeds and clears control_request; worker releases lock.
    jdb.transition_state(
        &job.job_id,
        JobState::Paused,
        Some(PauseReason::Preempted),
        Some("preempted by import"),
        None,
    )
    .unwrap();
    jdb.finish_attempt(&att.attempt_id, Some(0), None).unwrap();
    drop(guard1);

    let paused = jdb.get_job(&job.job_id).unwrap().unwrap();
    assert_eq!(paused.state, JobState::Paused);
    assert_eq!(paused.pause_reason, Some(PauseReason::Preempted));
    assert_eq!(paused.control_request, ControlRequest::None);

    // Re-queue and complete on attempt 2.
    jdb.transition_state(&job.job_id, JobState::Queued, None, None, None)
        .unwrap();
    let (att2, guard2) = jdb.start_attempt(&job.job_id, 4243, &lock_dir).unwrap();
    assert_eq!(att2.attempt_no, 2);

    // Stale attempt 1 progress update is rejected after finish_attempt.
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
    drop(guard2);

    // Terminal state refuses further transitions.
    assert!(jdb
        .transition_state(&job.job_id, JobState::Queued, None, None, None)
        .is_err());
    assert_eq!(jdb.list_attempts(&job.job_id).unwrap().len(), 2);
}

#[test]
fn start_attempt_holds_lock_before_commit_across_two_connections() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let cat_str = cat_path.to_string_lossy().into_owned();
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = JobsDatabase::default_path_for_catalog(&cat_path);

    let conn_worker = JobsDatabase::open_or_create(&jobs_path).unwrap();
    let conn_monitor = JobsDatabase::open_or_create(&jobs_path).unwrap();

    let job = conn_worker
        .create_job(&sample_job_input(&cat_path, None))
        .unwrap();
    let (att, guard) = conn_worker
        .start_attempt(&job.job_id, 1001, &lock_dir)
        .unwrap();

    // Immediately after commit on conn_worker, conn_monitor must see the attempt as alive.
    let interrupted = conn_monitor
        .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
        .unwrap();
    assert!(interrupted.is_empty());
    assert_eq!(
        conn_monitor.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Running
    );

    // Once the worker crashes (guard dropped without closing attempt), conn_monitor marks it interrupted.
    drop(guard);
    let interrupted = conn_monitor
        .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
        .unwrap();
    assert_eq!(interrupted, vec![job.job_id.clone()]);
    assert_eq!(
        conn_monitor.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Interrupted
    );
    let attempts = conn_monitor.list_attempts(&job.job_id).unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].attempt_id, att.attempt_id);
    assert!(attempts[0].finished_at.is_some());

    // Raw transition_state into Recovering without an attempt lock must be refused.
    assert!(conn_monitor
        .transition_state(&job.job_id, JobState::Recovering, None, None, None)
        .is_err());

    // Interrupted -> Recovering (with dedicated lock) -> Blocked -> Queued works per ADR 0013.
    let (rec_att, rec_guard) = conn_worker
        .start_recovery_attempt(&job.job_id, 1002, &lock_dir)
        .unwrap();
    assert_eq!(rec_att.attempt_no, 2);

    // While recovery guard is held, monitor must NOT mark Recovering back to Interrupted.
    let interrupted_during_recovery = conn_monitor
        .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
        .unwrap();
    assert!(interrupted_during_recovery.is_empty());
    assert_eq!(
        conn_monitor.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Recovering
    );

    // Atomically finish recovery attempt and transition to Blocked, then release guard.
    conn_worker
        .finish_attempt_and_transition(
            &job.job_id,
            &rec_att.attempt_id,
            JobState::Blocked,
            None,
            Some(0),
            Some("storage offline"),
            Some("STORAGE_OFFLINE"),
        )
        .unwrap();
    drop(rec_guard);
    conn_monitor
        .transition_state(&job.job_id, JobState::Queued, None, None, None)
        .unwrap();
}

#[test]
fn recovery_attempt_crash_is_detected_after_guard_release_across_two_connections() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let cat_str = cat_path.to_string_lossy().into_owned();
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = JobsDatabase::default_path_for_catalog(&cat_path);

    let conn_worker = JobsDatabase::open_or_create(&jobs_path).unwrap();
    let conn_monitor = JobsDatabase::open_or_create(&jobs_path).unwrap();

    let job = conn_worker
        .create_job(&sample_job_input(&cat_path, None))
        .unwrap();
    let (_att1, guard1) = conn_worker
        .start_attempt(&job.job_id, 4001, &lock_dir)
        .unwrap();
    drop(guard1);

    assert_eq!(
        conn_monitor
            .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
            .unwrap(),
        vec![job.job_id.clone()]
    );

    // Start recovery with a fresh attempt + OS lock.
    let (rec_att, rec_guard) = conn_worker
        .start_recovery_attempt(&job.job_id, 4002, &lock_dir)
        .unwrap();
    assert_eq!(rec_att.attempt_no, 2);

    // Alive while recovery guard is held.
    assert!(conn_monitor
        .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
        .unwrap()
        .is_empty());
    assert_eq!(
        conn_monitor.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Recovering
    );

    // Recovery worker crashes (guard released without closing attempt) -> detected as Interrupted.
    drop(rec_guard);
    assert_eq!(
        conn_monitor
            .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
            .unwrap(),
        vec![job.job_id.clone()]
    );
    assert_eq!(
        conn_monitor.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Interrupted
    );
    let attempts = conn_monitor.list_attempts(&job.job_id).unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(attempts[1].finished_at.is_some());
}

#[test]
fn stale_unfinished_attempt_cannot_overwrite_newer_attempt_progress() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();

    let job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (att_a, guard_a) = jdb.start_attempt(&job.job_id, 5001, &lock_dir).unwrap();

    // Simulate crash between Running -> Blocked transition and finish_attempt(att_a).
    jdb.transition_state(&job.job_id, JobState::Blocked, None, Some("offline"), None)
        .unwrap();
    drop(guard_a);

    // Progress update while in non-live state (Blocked) must be rejected even if att_a.finished_at IS NULL.
    assert!(jdb
        .update_progress(
            &job.job_id,
            &att_a.attempt_id,
            &JobProgressUpdate {
                progress_done: 99,
                ..Default::default()
            }
        )
        .is_err());

    // Requeue and start attempt B.
    jdb.transition_state(&job.job_id, JobState::Queued, None, None, None)
        .unwrap();
    let (att_b, _guard_b) = jdb.start_attempt(&job.job_id, 5002, &lock_dir).unwrap();

    jdb.update_progress(
        &job.job_id,
        &att_b.attempt_id,
        &JobProgressUpdate {
            progress_done: 42,
            message: Some("attempt B progress".into()),
            ..Default::default()
        },
    )
    .unwrap();

    // Late progress update from stale attempt A must be rejected and leave attempt B's progress intact.
    assert!(jdb
        .update_progress(
            &job.job_id,
            &att_a.attempt_id,
            &JobProgressUpdate {
                progress_done: 1,
                message: Some("stale attempt A".into()),
                ..Default::default()
            }
        )
        .is_err());

    let current = jdb.get_job(&job.job_id).unwrap().unwrap();
    assert_eq!(current.progress_done, 42);
    assert_eq!(current.message.as_deref(), Some("attempt B progress"));
}

#[test]
fn duplicate_finish_attempt_and_transition_cannot_revert_requeued_job() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();

    let job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (att_a, guard_a) = jdb.start_attempt(&job.job_id, 6001, &lock_dir).unwrap();

    // Finish attempt A and transition to Blocked, then release guard and requeue.
    jdb.finish_attempt_and_transition(
        &job.job_id,
        &att_a.attempt_id,
        JobState::Blocked,
        None,
        Some(1),
        Some("storage offline"),
        Some("STORAGE_OFFLINE"),
    )
    .unwrap();
    drop(guard_a);

    jdb.transition_state(&job.job_id, JobState::Queued, None, None, None)
        .unwrap();
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Queued
    );

    // Replaying the same finish notification for finished attempt A must be rejected
    // and must keep the job in Queued state.
    let err = jdb
        .finish_attempt_and_transition(
            &job.job_id,
            &att_a.attempt_id,
            JobState::Blocked,
            None,
            Some(1),
            Some("duplicate finish"),
            Some("STORAGE_OFFLINE"),
        )
        .unwrap_err();
    assert!(matches!(err, DbError::InvalidInput(_)));
    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Queued
    );
}

#[test]
fn finish_attempt_and_transition_rejects_live_target_states() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();

    let job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (att, _guard) = jdb.start_attempt(&job.job_id, 7001, &lock_dir).unwrap();

    for live_target in [
        JobState::Running,
        JobState::Pausing,
        JobState::Cancelling,
        JobState::Recovering,
    ] {
        let err = jdb
            .finish_attempt_and_transition(
                &job.job_id,
                &att.attempt_id,
                live_target,
                None,
                Some(0),
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(err, DbError::InvalidInput(_)));
    }

    assert_eq!(
        jdb.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Running
    );
    let attempts = jdb.list_attempts(&job.job_id).unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(attempts[0].finished_at.is_none());
}

#[test]
fn detect_interrupted_jobs_is_scoped_by_catalog_path_and_host_id() {
    let dir = tempdir().unwrap();
    let cat_a = dir.path().join("a.db");
    let cat_b = dir.path().join("a.sqlite");
    let lock_dir_a = SafetyLockDir::for_catalog_db(&cat_a).unwrap();
    let lock_dir_b = SafetyLockDir::for_catalog_db(&cat_b).unwrap();
    assert_ne!(lock_dir_a, lock_dir_b);

    // Both catalogs share the same jobs.db file (e.g. a-jobs.db).
    let shared_jobs_path = JobsDatabase::default_path_for_catalog(&cat_a);
    assert_eq!(
        shared_jobs_path,
        JobsDatabase::default_path_for_catalog(&cat_b)
    );
    let jdb = JobsDatabase::open_or_create(&shared_jobs_path).unwrap();

    let job_a = jdb.create_job(&sample_job_input(&cat_a, None)).unwrap();
    let job_b = jdb.create_job(&sample_job_input(&cat_b, None)).unwrap();
    let job_other_host = jdb
        .create_job(&sample_job_input_for_host(&cat_a, "host-other", None))
        .unwrap();

    let (_att_a, _guard_a) = jdb.start_attempt(&job_a.job_id, 2001, &lock_dir_a).unwrap();
    let (_att_b, _guard_b) = jdb.start_attempt(&job_b.job_id, 2002, &lock_dir_b).unwrap();
    let (_att_other, guard_other) = jdb
        .start_attempt(&job_other_host.job_id, 2003, &lock_dir_a)
        .unwrap();
    // Drop other host's lock to ensure host_id scoping prevents host-win from touching host-other.
    drop(guard_other);

    let found_a = jdb
        .detect_interrupted_jobs(&cat_a.to_string_lossy(), "host-win", &lock_dir_a)
        .unwrap();
    assert!(found_a.is_empty());
    assert_eq!(
        jdb.get_job(&job_a.job_id).unwrap().unwrap().state,
        JobState::Running
    );
    assert_eq!(
        jdb.get_job(&job_b.job_id).unwrap().unwrap().state,
        JobState::Running
    );
    assert_eq!(
        jdb.get_job(&job_other_host.job_id).unwrap().unwrap().state,
        JobState::Running
    );
}

#[test]
fn detect_interrupted_skips_when_newer_attempt_replaced_stale_candidate() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = dir.path().join("jobs.db");

    let conn_worker = JobsDatabase::open_or_create(&jobs_path).unwrap();
    let conn_monitor = JobsDatabase::open_or_create(&jobs_path).unwrap();

    let job = conn_worker
        .create_job(&sample_job_input(&cat_path, None))
        .unwrap();
    let (att_a, guard_a) = conn_worker
        .start_attempt(&job.job_id, 3001, &lock_dir)
        .unwrap();

    // Simulate conn_monitor having enumerated (job_id, att_a) before a concurrent pause/requeue/restart:
    conn_worker
        .request_control(&job.job_id, ControlRequest::Pause, Some(PauseReason::User))
        .unwrap();
    conn_worker
        .transition_state(
            &job.job_id,
            JobState::Paused,
            Some(PauseReason::User),
            None,
            None,
        )
        .unwrap();
    conn_worker
        .finish_attempt(&att_a.attempt_id, Some(0), None)
        .unwrap();
    drop(guard_a); // Attempt A's lock is now released!

    // Job is requeued and Attempt B starts running with a live lock.
    conn_worker
        .transition_state(&job.job_id, JobState::Queued, None, None, None)
        .unwrap();
    let (_att_b, _guard_b) = conn_worker
        .start_attempt(&job.job_id, 3002, &lock_dir)
        .unwrap();

    // Stale candidate (att_a) must NOT mark the now-running attempt B as interrupted.
    let marked = conn_monitor
        .try_mark_interrupted_if_matching(&job.job_id, Some(&att_a.attempt_id), &lock_dir)
        .unwrap();
    assert!(!marked);
    assert_eq!(
        conn_monitor.get_job(&job.job_id).unwrap().unwrap().state,
        JobState::Running
    );
}

#[test]
fn purge_finished_jobs_keeps_recent_and_preserves_failed_and_blocked() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();

    let mut completed_ids = Vec::new();
    for _ in 0..3 {
        let job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
        let (_att, _guard) = jdb.start_attempt(&job.job_id, 10, &lock_dir).unwrap();
        jdb.transition_state(&job.job_id, JobState::Completed, None, None, None)
            .unwrap();
        completed_ids.push(job.job_id);
    }

    let failed = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (_att, _guard) = jdb.start_attempt(&failed.job_id, 11, &lock_dir).unwrap();
    jdb.transition_state(&failed.job_id, JobState::Failed, None, None, Some("ERR"))
        .unwrap();

    let blocked = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    jdb.transition_state(&blocked.job_id, JobState::Blocked, None, None, None)
        .unwrap();

    let cat_b = dir.path().join("other.db");
    let lock_dir_b = SafetyLockDir::for_catalog_db(&cat_b).unwrap();
    let other_completed = jdb.create_job(&sample_job_input(&cat_b, None)).unwrap();
    let (_att, _guard) = jdb
        .start_attempt(&other_completed.job_id, 12, &lock_dir_b)
        .unwrap();
    jdb.transition_state(
        &other_completed.job_id,
        JobState::Completed,
        None,
        None,
        None,
    )
    .unwrap();

    // Scoped purge for cat_path must leave cat_b's completed job untouched, and count matches delete.
    let cat_a_str = cat_path.to_string_lossy().into_owned();
    let expected_a = jdb
        .count_purgeable_finished_jobs(Some(&cat_a_str), i64::MAX, 1)
        .unwrap();
    assert_eq!(expected_a, 2);
    let purged = jdb
        .purge_finished_jobs(Some(&cat_a_str), i64::MAX, 1)
        .unwrap();
    assert_eq!(purged, 2);

    let remaining = jdb.list_jobs(&JobFilter::default()).unwrap();
    assert_eq!(remaining.len(), 4); // 1 completed(A) + 1 completed(B) + 1 failed + 1 blocked
    assert!(jdb.get_job(&other_completed.job_id).unwrap().is_some());
    assert!(jdb.get_job(&failed.job_id).unwrap().is_some());
    assert!(jdb.get_job(&blocked.job_id).unwrap().is_some());

    // Unscoped purge (None) removes finished jobs across all catalogs.
    let expected_all = jdb
        .count_purgeable_finished_jobs(None, i64::MAX, 0)
        .unwrap();
    assert_eq!(expected_all, 2);
    assert_eq!(jdb.purge_finished_jobs(None, i64::MAX, 0).unwrap(), 2);
    assert!(jdb.get_job(&other_completed.job_id).unwrap().is_none());
}

#[test]
fn abnormal_state_transitions_and_read_only_open_follow_adr_0013() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = dir.path().join("jobs.db");
    let jdb = JobsDatabase::open_or_create(&jobs_path).unwrap();

    // Pausing -> Completed (race between pause request and completion)
    let j1 = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (_att1, _g1) = jdb.start_attempt(&j1.job_id, 100, &lock_dir).unwrap();
    assert_eq!(
        jdb.request_control(&j1.job_id, ControlRequest::Pause, Some(PauseReason::User))
            .unwrap(),
        JobState::Pausing
    );
    jdb.transition_state(
        &j1.job_id,
        JobState::Completed,
        None,
        Some("finished before pause"),
        None,
    )
    .unwrap();

    // Pausing -> Cancelling -> Interrupted -> Recovering -> Interrupted
    let j2 = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (_att2, _g2) = jdb.start_attempt(&j2.job_id, 101, &lock_dir).unwrap();
    jdb.request_control(&j2.job_id, ControlRequest::Pause, Some(PauseReason::User))
        .unwrap();
    assert_eq!(
        jdb.request_control(&j2.job_id, ControlRequest::Cancel, None)
            .unwrap(),
        JobState::Cancelling
    );
    jdb.transition_state(&j2.job_id, JobState::Interrupted, None, None, None)
        .unwrap();
    let (_rec_att, _rec_guard) = jdb.start_recovery_attempt(&j2.job_id, 103, &lock_dir).unwrap();
    jdb.transition_state(&j2.job_id, JobState::Interrupted, None, None, None)
        .unwrap();

    // Running -> Blocked -> Cancelled
    let j3 = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (_att3, _g3) = jdb.start_attempt(&j3.job_id, 102, &lock_dir).unwrap();
    jdb.transition_state(
        &j3.job_id,
        JobState::Blocked,
        None,
        Some("disconnected"),
        None,
    )
    .unwrap();
    assert_eq!(
        jdb.request_control(&j3.job_id, ControlRequest::Cancel, None)
            .unwrap(),
        JobState::Cancelled
    );

    // Read-only connection can inspect jobs and batch-loaded resources without mutating.
    let ro = JobsDatabase::open_read_only(&jobs_path).unwrap();
    let all = ro.list_jobs(&JobFilter::default()).unwrap();
    assert_eq!(all.len(), 3);
    assert!(all.iter().all(|j| j.resources.len() == 2));
}

#[test]
fn list_jobs_query_plans_avoid_temp_btree_for_latest_queries() {
    let dir = tempdir().unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();

    let explain = |sql: &str| -> Vec<String> {
        let mut stmt = jdb.conn.prepare(sql).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };

    let plan_all = explain(
        "EXPLAIN QUERY PLAN
         SELECT job_id FROM jobs
         WHERE 1=1
         ORDER BY updated_at DESC, job_id DESC
         LIMIT 50",
    );
    assert!(
        plan_all.iter().all(|p| !p.contains("USE TEMP B-TREE")),
        "unexpected temp B-tree in unfiltered list_jobs plan: {plan_all:?}"
    );

    let plan_by_catalog = explain(
        "EXPLAIN QUERY PLAN
         SELECT job_id FROM jobs
         WHERE 1=1 AND catalog_path = '/tmp/a.db'
         ORDER BY updated_at DESC, job_id DESC
         LIMIT 50",
    );
    assert!(
        plan_by_catalog.iter().all(|p| !p.contains("USE TEMP B-TREE")),
        "unexpected temp B-tree in catalog-filtered list_jobs plan: {plan_by_catalog:?}"
    );
}

#[test]
fn enqueue_job_with_limit_enforces_scope_and_frees_slot_on_start_or_cancel() {
    let dir = tempdir().unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();
    let lock_dir = SafetyLockDir::from_dir(dir.path().join(".locks"));
    let cat_a_path = dir.path().join("a.db");
    let cat_b_path = dir.path().join("b.db");
    let cat_a = cat_a_path.to_string_lossy().into_owned();

    assert!(jdb.enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 0).is_err());

    let j1 = jdb.enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 2).unwrap();
    let j2 = jdb.enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 2).unwrap();
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 2);

    // Queue full for (cat_a, test-host)
    assert!(jdb.enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 2).is_err());
    // Separate catalog is independent
    let _jb = jdb.enqueue_job_with_limit(&sample_job_input(&cat_b_path, None), 2).unwrap();

    // Starting j1 frees a slot
    let (_att1, _g1) = jdb.start_attempt(&j1.job_id, 100, &lock_dir).unwrap();
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 1);
    let _j3 = jdb.enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 2).unwrap();
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 2);

    // Cancelling j2 also frees a slot
    jdb.request_control(&j2.job_id, ControlRequest::Cancel, None).unwrap();
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 1);
    let _j4 = jdb.enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 2).unwrap();
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 2);
}

#[test]
fn list_schedulable_jobs_and_requeue_preempted_job_enforce_contract() {
    let dir = tempdir().unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();
    let lock_dir = SafetyLockDir::from_dir(dir.path().join(".locks"));
    let cat_a_path = dir.path().join("a.db");
    let cat_a = cat_a_path.to_string_lossy().into_owned();

    // Queued (included)
    let j_queued = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();

    // Paused(Preempted) (included, auto-requeue allowed)
    let j_preempted = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    let (att_p, g_p) = jdb.start_attempt(&j_preempted.job_id, 10, &lock_dir).unwrap();
    jdb.request_control(&j_preempted.job_id, ControlRequest::Pause, Some(PauseReason::Preempted))
        .unwrap();
    jdb.finish_attempt_and_transition(
        &j_preempted.job_id,
        &att_p.attempt_id,
        JobState::Paused,
        Some(PauseReason::Preempted),
        Some(0),
        Some("preempted"),
        None,
    )
    .unwrap();
    drop(g_p);

    // Paused(User) (included, auto-requeue MUST be refused)
    let j_user_paused = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    let (att_u, g_u) = jdb.start_attempt(&j_user_paused.job_id, 11, &lock_dir).unwrap();
    jdb.request_control(&j_user_paused.job_id, ControlRequest::Pause, Some(PauseReason::User))
        .unwrap();
    jdb.finish_attempt_and_transition(
        &j_user_paused.job_id,
        &att_u.attempt_id,
        JobState::Paused,
        Some(PauseReason::User),
        Some(0),
        Some("user paused"),
        None,
    )
    .unwrap();
    drop(g_u);

    // Completed & Cancelled & Failed & Blocked (excluded)
    let j_done = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    let (att_d, g_d) = jdb.start_attempt(&j_done.job_id, 12, &lock_dir).unwrap();
    jdb.finish_attempt_and_transition(&j_done.job_id, &att_d.attempt_id, JobState::Completed, None, Some(0), None, None).unwrap();
    drop(g_d);

    let j_cancel = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    jdb.request_control(&j_cancel.job_id, ControlRequest::Cancel, None).unwrap();

    let j_blocked = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    jdb.transition_state(&j_blocked.job_id, JobState::Blocked, None, Some("offline"), None).unwrap();

    let sched = jdb.list_schedulable_jobs(&cat_a, "host-win").unwrap();
    assert_eq!(sched.len(), 2, "Paused(User) must be excluded at query level");
    assert_eq!(sched[0].job.job_id, j_queued.job_id);
    assert_eq!(sched[0].latest_attempt_no, 0);
    assert_eq!(sched[1].job.job_id, j_preempted.job_id);
    assert_eq!(sched[1].latest_attempt_no, 1);
    assert!(sched.iter().all(|entry| entry.job.resources.len() == 2));

    // Requeue rejects max_queued_jobs=0, Queued, and Paused(User), accepts Paused(Preempted)
    assert!(jdb.requeue_preempted_job(&j_preempted.job_id, 0).is_err());
    assert!(jdb.requeue_preempted_job(&j_queued.job_id, 10).is_err());
    assert!(jdb.requeue_preempted_job(&j_user_paused.job_id, 10).is_err());
    assert!(jdb.requeue_preempted_job(&j_preempted.job_id, 10).unwrap());
    let after = jdb.get_job(&j_preempted.job_id).unwrap().unwrap();
    assert_eq!(after.state, JobState::Queued);
    assert_eq!(after.pause_reason, None);
    assert_eq!(after.control_request, ControlRequest::None);
}

#[test]
fn requeue_preempted_job_respects_max_queued_jobs_and_keeps_paused_when_full() {
    let dir = tempdir().unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();
    let lock_dir = SafetyLockDir::from_dir(dir.path().join(".locks"));
    let cat_a_path = dir.path().join("a.db");
    let cat_a = cat_a_path.to_string_lossy().into_owned();

    // Enqueue A with limit 1, start it, and pause it as Preempted.
    let a = jdb
        .enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 1)
        .unwrap();
    let (att_a, guard_a) = jdb.start_attempt(&a.job_id, 1, &lock_dir).unwrap();
    jdb.request_control(&a.job_id, ControlRequest::Pause, Some(PauseReason::Preempted))
        .unwrap();
    jdb.finish_attempt_and_transition(
        &a.job_id,
        &att_a.attempt_id,
        JobState::Paused,
        Some(PauseReason::Preempted),
        Some(0),
        Some("preempted"),
        None,
    )
    .unwrap();
    drop(guard_a);

    // Fill the queue (limit 1) with job B.
    let b = jdb
        .enqueue_job_with_limit(&sample_job_input(&cat_a_path, None), 1)
        .unwrap();
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 1);

    // Requeueing A while full must return Ok(false) and keep A in Paused(Preempted).
    assert!(!jdb.requeue_preempted_job(&a.job_id, 1).unwrap());
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 1);
    let a_still_paused = jdb.get_job(&a.job_id).unwrap().unwrap();
    assert_eq!(a_still_paused.state, JobState::Paused);
    assert_eq!(a_still_paused.pause_reason, Some(PauseReason::Preempted));

    // Cancelling B frees the slot; requeueing A now succeeds.
    jdb.request_control(&b.job_id, ControlRequest::Cancel, None)
        .unwrap();
    assert!(jdb.requeue_preempted_job(&a.job_id, 1).unwrap());
    assert_eq!(jdb.count_queued_jobs(&cat_a, "host-win").unwrap(), 1);
    let a_queued = jdb.get_job(&a.job_id).unwrap().unwrap();
    assert_eq!(a_queued.state, JobState::Queued);
}

#[test]
fn conditional_block_helpers_preserve_concurrent_and_user_paused_states() {
    let dir = tempdir().unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();
    let lock_dir = SafetyLockDir::from_dir(dir.path().join(".locks"));
    let cat_a_path = dir.path().join("a.db");

    // 1. Queued job blocked when attempt_no matches, preserved when stale or already Running.
    let q = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    assert_eq!(jdb.latest_attempt_no(&q.job_id).unwrap(), 0);
    assert!(!jdb
        .block_queued_job_if_unchanged(&q.job_id, 1, "stale", Some("STALE"))
        .unwrap());
    assert_eq!(jdb.get_job(&q.job_id).unwrap().unwrap().state, JobState::Queued);

    let (_att_q, _g_q) = jdb.start_attempt(&q.job_id, 10, &lock_dir).unwrap();
    assert!(!jdb
        .block_queued_job_if_unchanged(&q.job_id, 0, "lost race", Some("RACE"))
        .unwrap());
    assert_eq!(
        jdb.get_job(&q.job_id).unwrap().unwrap().state,
        JobState::Running,
        "conditional block must never overwrite a Running worker"
    );

    let q2 = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    assert!(jdb
        .block_queued_job_if_unchanged(&q2.job_id, 0, "offline", Some("PRECHECK_FAILED"))
        .unwrap());
    assert_eq!(
        jdb.get_job(&q2.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );

    // 2. Paused(Preempted) blocked conditionally; Paused(User) and Running are untouched.
    let p_user = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    let (att_u, g_u) = jdb.start_attempt(&p_user.job_id, 11, &lock_dir).unwrap();
    jdb.request_control(&p_user.job_id, ControlRequest::Pause, Some(PauseReason::User))
        .unwrap();
    jdb.finish_attempt_and_transition(
        &p_user.job_id,
        &att_u.attempt_id,
        JobState::Paused,
        Some(PauseReason::User),
        Some(0),
        None,
        None,
    )
    .unwrap();
    drop(g_u);
    assert!(!jdb
        .block_preempted_job_if_unchanged(&p_user.job_id, 1, "bad", Some("PRECHECK_FAILED"))
        .unwrap());
    assert_eq!(
        jdb.get_job(&p_user.job_id).unwrap().unwrap().state,
        JobState::Paused
    );

    let p_pre = jdb.create_job(&sample_job_input(&cat_a_path, None)).unwrap();
    let (att_p, g_p) = jdb.start_attempt(&p_pre.job_id, 12, &lock_dir).unwrap();
    jdb.request_control(
        &p_pre.job_id,
        ControlRequest::Pause,
        Some(PauseReason::Preempted),
    )
    .unwrap();
    jdb.finish_attempt_and_transition(
        &p_pre.job_id,
        &att_p.attempt_id,
        JobState::Paused,
        Some(PauseReason::Preempted),
        Some(0),
        None,
        None,
    )
    .unwrap();
    drop(g_p);
    assert!(!jdb
        .block_preempted_job_if_unchanged(&p_pre.job_id, 0, "stale", Some("PRECHECK_FAILED"))
        .unwrap());
    assert!(jdb
        .block_preempted_job_if_unchanged(&p_pre.job_id, 1, "catalog mismatch", Some("PRECHECK_FAILED"))
        .unwrap());
    let blocked_pre = jdb.get_job(&p_pre.job_id).unwrap().unwrap();
    assert_eq!(blocked_pre.state, JobState::Blocked);
    assert_eq!(blocked_pre.pause_reason, None);
    assert_eq!(blocked_pre.control_request, ControlRequest::None);
}

#[test]
fn set_op_group_id_if_null_returns_persisted_value_and_adopt_queued_attempt_is_atomic() {
    let dir = tempdir().unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();
    let lock_dir = SafetyLockDir::from_dir(dir.path().join(".locks"));
    let cat_a_path = dir.path().join("a.db");

    // 1. set_op_group_id_if_null sets once and returns the winning value on subsequent races.
    let mut gid_input = sample_job_input(&cat_a_path, None);
    gid_input.op_group_id = None;
    let job_gid = jdb.create_job(&gid_input).unwrap();
    assert_eq!(
        jdb.set_op_group_id_if_null(&job_gid.job_id, "group-A")
            .unwrap(),
        "group-A"
    );
    assert_eq!(
        jdb.set_op_group_id_if_null(&job_gid.job_id, "group-B")
            .unwrap(),
        "group-A"
    );
    assert_eq!(
        jdb.get_job(&job_gid.job_id)
            .unwrap()
            .unwrap()
            .op_group_id
            .as_deref(),
        Some("group-A")
    );

    // 2. adopt_queued_attempt rejects stale attempt generation without mutating job state,
    //    op_group_id, or job_resources.
    let mut queued_input = sample_job_input(&cat_a_path, None);
    queued_input.op_group_id = None;
    let queued = jdb.create_job(&queued_input).unwrap();
    let extra_res = vec![JobResourceSpec {
        kind: ResourceKind::Storage,
        id: "extra_storage".to_string(),
        mode: LockMode::Exclusive,
    }];
    assert!(jdb
        .adopt_queued_attempt(
            &queued.job_id,
            99,
            100,
            &lock_dir,
            Some("stale-gid"),
            &extra_res,
        )
        .is_err());
    let still_queued = jdb.get_job(&queued.job_id).unwrap().unwrap();
    assert_eq!(still_queued.state, JobState::Queued);
    assert_eq!(still_queued.op_group_id, None);
    assert_eq!(still_queued.resources.len(), 2);

    // 3. First adopter wins atomically and sets op_group_id + merges resources; second adopter
    //    is rejected without mutating op_group_id or resources.
    let (att1, guard1, eff1) = jdb
        .adopt_queued_attempt(
            &queued.job_id,
            0,
            101,
            &lock_dir,
            Some("winner-gid"),
            &extra_res,
        )
        .unwrap();
    assert_eq!(att1.attempt_no, 1);
    assert_eq!(eff1.as_deref(), Some("winner-gid"));
    let second_res = vec![JobResourceSpec {
        kind: ResourceKind::Storage,
        id: "loser_storage".to_string(),
        mode: LockMode::Exclusive,
    }];
    assert!(jdb
        .adopt_queued_attempt(
            &queued.job_id,
            0,
            102,
            &lock_dir,
            Some("loser-gid"),
            &second_res,
        )
        .is_err());
    let running = jdb.get_job(&queued.job_id).unwrap().unwrap();
    assert_eq!(running.state, JobState::Running);
    assert_eq!(running.op_group_id.as_deref(), Some("winner-gid"));
    assert_eq!(running.resources.len(), 3);
    assert!(running.resources.iter().all(|r| r.id != "loser_storage"));
    drop(guard1);
}

#[test]
fn list_recent_job_summaries_filters_host_before_limit() {
    let dir = tempdir().unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();
    let cat_a_path = dir.path().join("a.db");
    let cat_a = cat_a_path.to_string_lossy().into_owned();

    let host_a_job = jdb
        .create_job(&sample_job_input_for_host(&cat_a_path, "host-A", None))
        .unwrap();
    for _ in 0..105 {
        jdb.create_job(&sample_job_input_for_host(&cat_a_path, "host-B", None))
            .unwrap();
    }

    let host_a_summaries = jdb
        .list_recent_job_summaries(&cat_a, "host-A", 100)
        .unwrap();
    assert_eq!(host_a_summaries.len(), 1);
    assert_eq!(host_a_summaries[0].job_id, host_a_job.job_id);
}

#[test]
fn detect_interrupted_preserves_stop_requests_and_try_start_recovery_distinguishes_conflict() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let cat_str = cat_path.to_string_lossy().into_owned();
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jdb = JobsDatabase::open_or_create(&dir.path().join("jobs.db")).unwrap();

    // 1. Dead Cancelling job -> preserves control_request='cancel', pause_reason=None
    let cancel_job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (_att, guard) = jdb.start_attempt(&cancel_job.job_id, 101, &lock_dir).unwrap();
    jdb.request_control(&cancel_job.job_id, ControlRequest::Cancel, None)
        .unwrap();
    drop(guard);

    // 2. Dead user Pausing job -> preserves control_request='pause', pause_reason='user'
    let user_pause_job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (_att, guard) = jdb
        .start_attempt(&user_pause_job.job_id, 102, &lock_dir)
        .unwrap();
    jdb.request_control(
        &user_pause_job.job_id,
        ControlRequest::Pause,
        Some(PauseReason::User),
    )
    .unwrap();
    drop(guard);

    // 3. Dead preempted Pausing job -> preserves control_request='pause', pause_reason='preempted'
    let preempt_job = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let (_att, guard) = jdb
        .start_attempt(&preempt_job.job_id, 103, &lock_dir)
        .unwrap();
    jdb.request_control(
        &preempt_job.job_id,
        ControlRequest::Pause,
        Some(PauseReason::Preempted),
    )
    .unwrap();
    drop(guard);

    let detected = jdb
        .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
        .unwrap();
    assert_eq!(detected.len(), 3);

    let c = jdb.get_job(&cancel_job.job_id).unwrap().unwrap();
    assert_eq!(c.state, JobState::Interrupted);
    assert_eq!(c.control_request, ControlRequest::Cancel);
    assert_eq!(c.pause_reason, None);

    let up = jdb.get_job(&user_pause_job.job_id).unwrap().unwrap();
    assert_eq!(up.state, JobState::Interrupted);
    assert_eq!(up.control_request, ControlRequest::Pause);
    assert_eq!(up.pause_reason, Some(PauseReason::User));

    let pp = jdb.get_job(&preempt_job.job_id).unwrap().unwrap();
    assert_eq!(pp.state, JobState::Interrupted);
    assert_eq!(pp.control_request, ControlRequest::Pause);
    assert_eq!(pp.pause_reason, Some(PauseReason::Preempted));

    // start_recovery_attempt / try_start_recovery_attempt preserves stop metadata while Recovering
    let (rec_att, rec_guard) = jdb
        .try_start_recovery_attempt(&cancel_job.job_id, 200, &lock_dir)
        .unwrap()
        .expect("should claim interrupted job");
    let rec = jdb.get_job(&cancel_job.job_id).unwrap().unwrap();
    assert_eq!(rec.state, JobState::Recovering);
    assert_eq!(rec.control_request, ControlRequest::Cancel);
    // Concurrent claim returns Ok(None) (not Err)
    assert!(jdb
        .try_start_recovery_attempt(&cancel_job.job_id, 201, &lock_dir)
        .unwrap()
        .is_none());
    // If recovery itself crashes, subsequent detect_interrupted_jobs still preserves Cancel
    drop(rec_guard);
    let redetected = jdb
        .detect_interrupted_jobs(&cat_str, "host-win", &lock_dir)
        .unwrap();
    assert_eq!(redetected, vec![cancel_job.job_id.clone()]);
    let c2 = jdb.get_job(&cancel_job.job_id).unwrap().unwrap();
    assert_eq!(c2.control_request, ControlRequest::Cancel);
    let _ = rec_att;
}

#[test]
fn jobs_v1_migrates_to_v2_and_schedule_runs_enforce_invariants() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = dir.path().join("jobs.db");

    // 1. Seed a legacy v1 jobs.db manually and verify read-only open succeeds without migration
    //    while open_existing upgrades cleanly to v2 preserving existing rows.
    let v1_sql = "
PRAGMA foreign_keys = ON;
BEGIN;
PRAGMA user_version = 1;
CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at INTEGER NOT NULL) STRICT;
CREATE TABLE jobs (
    job_id TEXT PRIMARY KEY CHECK(length(job_id) > 0),
    catalog_path TEXT NOT NULL CHECK(length(catalog_path) > 0),
    catalog_id TEXT,
    host_id TEXT NOT NULL CHECK(length(host_id) > 0),
    op_type TEXT NOT NULL CHECK(length(op_type) > 0),
    op_group_id TEXT,
    args_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','running','pausing','paused','cancelling','cancelled','interrupted','recovering','blocked','completed','failed')),
    pause_reason TEXT CHECK(pause_reason IS NULL OR pause_reason IN ('user','preempted')),
    control_request TEXT NOT NULL DEFAULT 'none' CHECK(control_request IN ('none','pause','cancel')),
    priority TEXT NOT NULL DEFAULT 'normal' CHECK(priority IN ('high','normal','low')),
    resume_policy TEXT NOT NULL DEFAULT 'manual' CHECK(resume_policy IN ('auto','manual')),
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
    resource_kind TEXT NOT NULL CHECK(resource_kind IN ('catalog','storage','io_group')),
    resource_id TEXT NOT NULL,
    lock_mode TEXT NOT NULL CHECK(lock_mode IN ('shared','exclusive')),
    PRIMARY KEY(job_id, resource_kind, resource_id)
) STRICT, WITHOUT ROWID;
INSERT INTO schema_migrations VALUES (1, 'jobs_v1_initial', 100);
COMMIT;
";
    {
        let conn = Connection::open(&jobs_path).unwrap();
        conn.execute_batch(v1_sql).unwrap();
    }
    let cat_str = cat_path.to_string_lossy().into_owned();
    let ro = JobsDatabase::open_read_only(&jobs_path).unwrap();
    assert!(ro.list_schedule_runs(&cat_str, "host-win").unwrap().is_empty());
    drop(ro);

    let jdb = JobsDatabase::open_existing(&jobs_path).unwrap();
    let uv: i64 = jdb.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    assert_eq!(uv, JOBS_SCHEMA_VERSION);

    let every_ns = 3_600_000_000_000i64; // 1h
    let make_in = |now_ns: i64, max_q: usize| ScheduleTriggerInput {
        task_id: "nightly-verify".into(),
        every_ns,
        max_consecutive_failures: 2,
        max_queued_jobs: max_q,
        now_ns,
        job: sample_job_input(&cat_path, Some("cat-1".into())),
    };

    // 2. First trigger enqueues immediately with coalesced_missed=0.
    let t0 = 1_000_000_000_000i64;
    let first_id = match jdb.try_trigger_scheduled_task(&make_in(t0, 2)).unwrap() {
        ScheduleTriggerOutcome::Enqueued {
            job_id,
            coalesced_missed: 0,
        } => job_id,
        other => panic!("expected Enqueued(0), got {other:?}"),
    };

    // 3. Overlap prevention: while job is queued/running, skip even after 10 intervals.
    match jdb
        .try_trigger_scheduled_task(&make_in(t0 + every_ns * 10, 2))
        .unwrap()
    {
        ScheduleTriggerOutcome::SkippedActive { ref job_id } if job_id == &first_id => {}
        other => panic!("expected SkippedActive, got {other:?}"),
    }

    // Complete first job -> NotDue before 1h.
    let (_, g1) = jdb.start_attempt(&first_id, 100, &lock_dir).unwrap();
    jdb.transition_state(&first_id, JobState::Completed, None, None, None)
        .unwrap();
    drop(g1);
    match jdb
        .try_trigger_scheduled_task(&make_in(t0 + every_ns / 2, 2))
        .unwrap()
    {
        ScheduleTriggerOutcome::NotDue { next_due_at } => assert_eq!(next_due_at, t0 + every_ns),
        other => panic!("expected NotDue, got {other:?}"),
    }

    // 4. Sleep coalescing: 4 intervals elapsed -> enqueue 1 job with coalesced_missed=3.
    let t1 = t0 + every_ns * 4;
    let second_id = match jdb.try_trigger_scheduled_task(&make_in(t1, 2)).unwrap() {
        ScheduleTriggerOutcome::Enqueued {
            job_id,
            coalesced_missed: 3,
        } => job_id,
        other => panic!("expected Enqueued(3), got {other:?}"),
    };

    // 5. Queue backpressure does not advance last_triggered_at.
    let (_, g2) = jdb.start_attempt(&second_id, 101, &lock_dir).unwrap();
    jdb.transition_state(&second_id, JobState::Failed, None, None, Some("ERR"))
        .unwrap();
    drop(g2);
    let _blocker = jdb.create_job(&sample_job_input(&cat_path, None)).unwrap();
    let t2 = t1 + every_ns;
    match jdb.try_trigger_scheduled_task(&make_in(t2, 1)).unwrap() {
        ScheduleTriggerOutcome::SkippedQueueFull { .. } => {}
        other => panic!("expected SkippedQueueFull, got {other:?}"),
    }
    // Calling again still sees consecutive_failures == 1 (no double increment).
    let runs = jdb.list_schedule_runs(&cat_str, "host-win").unwrap();
    assert_eq!(runs[0].consecutive_failures, 1);
    assert_eq!(runs[0].last_triggered_at, Some(t1));

    // Raise queue limit -> runs again, fails second time -> hits max_consecutive_failures=2.
    let third_id = match jdb.try_trigger_scheduled_task(&make_in(t2, 5)).unwrap() {
        ScheduleTriggerOutcome::Enqueued { job_id, .. } => job_id,
        other => panic!("expected Enqueued, got {other:?}"),
    };
    let (_, g3) = jdb.start_attempt(&third_id, 102, &lock_dir).unwrap();
    jdb.transition_state(&third_id, JobState::Failed, None, None, Some("ERR"))
        .unwrap();
    drop(g3);

    match jdb
        .try_trigger_scheduled_task(&make_in(t2 + every_ns * 2, 5))
        .unwrap()
    {
        ScheduleTriggerOutcome::SkippedMaxFailures {
            consecutive_failures: 2,
        } => {}
        other => panic!("expected SkippedMaxFailures(2), got {other:?}"),
    }

    // Reset failures allows auto-triggering again.
    assert!(jdb
        .reset_schedule_failures(&cat_str, "host-win", "nightly-verify")
        .unwrap());
    match jdb
        .try_trigger_scheduled_task(&make_in(t2 + every_ns * 2, 5))
        .unwrap()
    {
        ScheduleTriggerOutcome::Enqueued {
            coalesced_missed: 1,
            ..
        } => {}
        other => panic!("expected Enqueued after reset, got {other:?}"),
    }
}

#[test]
fn schedule_reconciles_resumed_blocked_job_and_supersedes_stale_blocked_job() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = dir.path().join("jobs.db");
    let jdb = JobsDatabase::open_or_create(&jobs_path).unwrap();
    let cat_str = cat_path.to_string_lossy().into_owned();
    let every_ns = 3_600_000_000_000i64;
    let t0 = 1_000_000_000_000i64;
    let make_in = |now_ns: i64| ScheduleTriggerInput {
        task_id: "ac-verify".into(),
        every_ns,
        max_consecutive_failures: 2,
        max_queued_jobs: 5,
        now_ns,
        job: sample_job_input(&cat_path, Some("cat-1".into())),
    };

    // Case A: Blocked -> reconciled -> resumed -> Failed MUST increment consecutive_failures.
    let j1 = match jdb.try_trigger_scheduled_task(&make_in(t0)).unwrap() {
        ScheduleTriggerOutcome::Enqueued { job_id, .. } => job_id,
        other => panic!("expected Enqueued, got {other:?}"),
    };
    let (_, g1) = jdb.start_attempt(&j1, 200, &lock_dir).unwrap();
    jdb.transition_state(&j1, JobState::Blocked, None, Some("battery"), Some("ON_BATTERY"))
        .unwrap();
    drop(g1);
    assert!(matches!(
        jdb.try_trigger_scheduled_task(&make_in(t0 + 10)).unwrap(),
        ScheduleTriggerOutcome::NotDue { .. }
    ));
    let runs_blocked = jdb.list_schedule_runs(&cat_str, "host-win").unwrap();
    assert_eq!(runs_blocked[0].last_outcome.as_deref(), Some("blocked"));
    assert_eq!(runs_blocked[0].consecutive_failures, 0);

    // Resume the SAME job and fail it.
    jdb.transition_state(&j1, JobState::Queued, None, None, None)
        .unwrap();
    let (_, g1b) = jdb.start_attempt(&j1, 201, &lock_dir).unwrap();
    jdb.transition_state(&j1, JobState::Failed, None, Some("boom"), Some("ERR"))
        .unwrap();
    drop(g1b);
    assert!(matches!(
        jdb.try_trigger_scheduled_task(&make_in(t0 + 20)).unwrap(),
        ScheduleTriggerOutcome::NotDue { .. }
    ));
    let runs_failed = jdb.list_schedule_runs(&cat_str, "host-win").unwrap();
    assert_eq!(runs_failed[0].last_outcome.as_deref(), Some("failed"));
    assert_eq!(runs_failed[0].consecutive_failures, 1);

    // Case B: Blocked job superseded by next scheduled interval is atomically cancelled.
    let j2 = match jdb
        .try_trigger_scheduled_task(&make_in(t0 + every_ns))
        .unwrap()
    {
        ScheduleTriggerOutcome::Enqueued { job_id, .. } => job_id,
        other => panic!("expected Enqueued, got {other:?}"),
    };
    let (_, g2) = jdb.start_attempt(&j2, 202, &lock_dir).unwrap();
    jdb.transition_state(&j2, JobState::Blocked, None, Some("battery"), Some("ON_BATTERY"))
        .unwrap();
    drop(g2);

    let j3 = match jdb
        .try_trigger_scheduled_task(&make_in(t0 + every_ns * 2))
        .unwrap()
    {
        ScheduleTriggerOutcome::Enqueued { job_id, .. } => job_id,
        other => panic!("expected Enqueued, got {other:?}"),
    };
    assert_ne!(j2, j3);
    let old = jdb.get_job(&j2).unwrap().unwrap();
    assert_eq!(old.state, JobState::Cancelled);
    assert_eq!(old.error_code.as_deref(), Some("SUPERSEDED_BY_SCHEDULE"));
    assert!(jdb
        .transition_state(&j2, JobState::Queued, None, None, None)
        .is_err());

    let states = jdb.get_job_states_batch(&[j1, j2, j3.clone()]).unwrap();
    assert_eq!(states.get(&j3), Some(&JobState::Queued));
}

#[test]
fn schedule_rejects_missing_catalog_id_and_reconcile_never_inserts() {
    let dir = tempdir().unwrap();
    let cat_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&cat_path).unwrap();
    let jobs_path = dir.path().join("jobs.db");
    let jdb = JobsDatabase::open_or_create(&jobs_path).unwrap();
    let cat_str = cat_path.to_string_lossy().into_owned();
    let every_ns = 3_600_000_000_000i64;
    let t0 = 1_000_000_000_000i64;

    // Missing catalog_id must be rejected without creating a job or schedule_runs row.
    let err = jdb
        .try_trigger_scheduled_task(&ScheduleTriggerInput {
            task_id: "no-cat".into(),
            every_ns,
            max_consecutive_failures: 3,
            max_queued_jobs: 5,
            now_ns: t0,
            job: sample_job_input(&cat_path, None),
        })
        .unwrap_err();
    assert!(matches!(err, DbError::InvalidInput(_)));
    assert!(jdb.list_schedule_runs(&cat_str, "host-win").unwrap().is_empty());
    assert_eq!(jdb.count_queued_jobs(&cat_str, "host-win").unwrap(), 0);

    // Enqueue valid job, fail it, then call reconcile_scheduled_task: updates outcome only,
    // never inserts a new job or advances last_triggered_at.
    let j1 = match jdb
        .try_trigger_scheduled_task(&ScheduleTriggerInput {
            task_id: "ok-task".into(),
            every_ns,
            max_consecutive_failures: 3,
            max_queued_jobs: 5,
            now_ns: t0,
            job: sample_job_input(&cat_path, Some("cat-1".into())),
        })
        .unwrap()
    {
        ScheduleTriggerOutcome::Enqueued { job_id, .. } => job_id,
        other => panic!("expected Enqueued, got {other:?}"),
    };
    let (_, g1) = jdb.start_attempt(&j1, 300, &lock_dir).unwrap();
    jdb.transition_state(&j1, JobState::Failed, None, Some("err"), Some("ERR"))
        .unwrap();
    drop(g1);

    jdb.reconcile_scheduled_task(&cat_str, "host-win", "ok-task", t0 + every_ns * 5)
        .unwrap();
    assert_eq!(jdb.count_queued_jobs(&cat_str, "host-win").unwrap(), 0);
    let runs = jdb.list_schedule_runs(&cat_str, "host-win").unwrap();
    assert_eq!(runs[0].last_triggered_at, Some(t0));
    assert_eq!(runs[0].last_outcome.as_deref(), Some("failed"));
    assert_eq!(runs[0].consecutive_failures, 1);
}

#[test]
fn concurrent_open_or_create_never_exposes_uninitialized_user_version_zero() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    for _ in 0..20 {
        let dir = tempdir().unwrap();
        let jobs_path = dir.path().join("jobs.db");
        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..2 {
            let p = jobs_path.clone();
            let flag = Arc::clone(&done);
            readers.push(thread::spawn(move || {
                while !flag.load(Ordering::Acquire) {
                    if p.exists() {
                        if let Err(err) = JobsDatabase::open_read_only(&p) {
                            let msg = err.to_string();
                            assert!(
                                !msg.contains("user_version=0"),
                                "reader observed uninitialized jobs.db: {msg}"
                            );
                        }
                    }
                    thread::yield_now();
                }
            }));
        }

        let _jdb = JobsDatabase::open_or_create(&jobs_path).unwrap();
        done.store(true, Ordering::Release);
        for r in readers {
            r.join().unwrap();
        }
        assert!(JobsDatabase::open_read_only(&jobs_path).is_ok());
    }
}
