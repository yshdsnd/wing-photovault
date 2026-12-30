mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use common::{wingpv_bin, TestVault};
use wing_photovault_core::safety_lock::{LockMode, SafetyLockDir};
use wing_photovault_db::{
    ControlRequest, Database, JobPriority, JobResourceSpec, JobState, JobsDatabase, NewJobInput,
    PauseReason, ResourceKind, ResumePolicy,
};

fn canonical_path_str(p: &Path) -> String {
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn queued_args_json(argv: &[&str]) -> String {
    serde_json::json!({
        "schema_version": 1,
        "argv": argv,
    })
    .to_string()
}

fn catalog_id_for(db_path: &Path) -> String {
    let db = Database::open_read_only(db_path).expect("open catalog read-only");
    db.catalog_id()
        .expect("read catalog_id")
        .expect("catalog_id must be present")
}

fn storage_resource(id: &str, mode: LockMode) -> JobResourceSpec {
    JobResourceSpec {
        kind: ResourceKind::Storage,
        id: id.to_string(),
        mode,
    }
}

fn catalog_resource() -> JobResourceSpec {
    JobResourceSpec {
        kind: ResourceKind::Catalog,
        id: "catalog".to_string(),
        mode: LockMode::Shared,
    }
}

#[test]
fn worker_adoption_reuses_queued_job_and_rejects_mismatches() {
    let vault = TestVault::new("worker-adoption");
    vault.write_file("ssd_hot", "2026/2026_01_01/IMG_0001.JPG", b"dummy-jpg-1");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let queued = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![catalog_resource(), storage_resource("ssd_hot", LockMode::Exclusive)],
        })
        .expect("create queued job");

    // Non-worker command with --job-id must be rejected.
    let bad_cmd = vault.run(&["--job-id", &queued.job_id, "stats"]);
    assert!(!bad_cmd.status.success(), "--job-id must reject stats");

    // Mismatched op_type must fail without mutating the queued row.
    let bad_op = vault.run(&["--job-id", &queued.job_id, "verify", "ssd_hot"]);
    assert!(!bad_op.status.success(), "--job-id must reject op_type mismatch");
    assert_eq!(
        jobs_db.get_job(&queued.job_id).unwrap().unwrap().state,
        JobState::Queued
    );

    // Matching scan adopts the exact queued job row and completes without duplicating.
    vault.run_ok(&["--job-id", &queued.job_id, "scan", "ssd_hot"]);
    let all = jobs_db
        .list_jobs(&wing_photovault_db::JobFilter::default())
        .expect("list jobs");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].job_id, queued.job_id);
    assert_eq!(all[0].state, JobState::Completed);
}

#[test]
fn jobs_run_dispatches_independent_jobs_and_blocks_offline_storage() {
    let vault = TestVault::new("jobs-run-independent-and-blocked");
    vault.write_file("ssd_hot", "2026/2026_02_01/IMG_0001.JPG", b"dummy-hot-1");
    vault.write_file("ssd_warm", "2026/2026_02_02/IMG_0002.JPG", b"dummy-warm-2");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let j_hot = jobs_db
        .enqueue_job_with_limit(
            &NewJobInput {
                catalog_path: cat_path.clone(),
                catalog_id: Some(cat_id.clone()),
                host_id: "e2e-test-host".to_string(),
                op_type: "scan".to_string(),
                op_group_id: None,
                args_json: queued_args_json(&["scan", "ssd_hot"]),
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Auto,
                resources: vec![
                    catalog_resource(),
                    storage_resource("ssd_hot", LockMode::Exclusive),
                ],
            },
            10,
        )
        .unwrap();
    let j_warm = jobs_db
        .enqueue_job_with_limit(
            &NewJobInput {
                catalog_path: cat_path.clone(),
                catalog_id: Some(cat_id.clone()),
                host_id: "e2e-test-host".to_string(),
                op_type: "scan".to_string(),
                op_group_id: None,
                args_json: queued_args_json(&["scan", "ssd_warm"]),
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Auto,
                resources: vec![
                    catalog_resource(),
                    storage_resource("ssd_warm", LockMode::Exclusive),
                ],
            },
            10,
        )
        .unwrap();

    // Take hdd_archive offline so the third job must transition to Blocked.
    let offline_dir = vault.root_dir.join("hdd_archive_offline");
    fs::rename(&vault.hdd_archive, &offline_dir).expect("take hdd_archive offline");
    let j_offline = jobs_db
        .enqueue_job_with_limit(
            &NewJobInput {
                catalog_path: cat_path,
                catalog_id: Some(cat_id),
                host_id: "e2e-test-host".to_string(),
                op_type: "scan".to_string(),
                op_group_id: None,
                args_json: queued_args_json(&["scan", "hdd_archive"]),
                priority: JobPriority::Low,
                resume_policy: ResumePolicy::Auto,
                resources: vec![
                    catalog_resource(),
                    storage_resource("hdd_archive", LockMode::Exclusive),
                ],
            },
            10,
        )
        .unwrap();

    let report = vault.run_json(&["jobs", "run", "--interval-ms", "100"]);
    assert_eq!(report["dispatched"], 2, "expected 2 dispatched: {report}");
    assert_eq!(report["blocked"], 1, "expected 1 blocked: {report}");

    assert_eq!(
        jobs_db.get_job(&j_hot.job_id).unwrap().unwrap().state,
        JobState::Completed
    );
    assert_eq!(
        jobs_db.get_job(&j_warm.job_id).unwrap().unwrap().state,
        JobState::Completed
    );
    assert_eq!(
        jobs_db.get_job(&j_offline.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );
}

#[test]
fn jobs_run_preempts_low_verify_for_high_scan_and_auto_requeues_to_completion() {
    let vault = TestVault::new("jobs-run-preempt-and-requeue");
    for i in 0..3 {
        vault.write_file(
            "hdd_archive",
            &format!("2026/2026_03_01/IMG_{i:04}.JPG"),
            format!("dummy-hdd-payload-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "hdd_archive"]);

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    // Enqueue a Low verify job that pauses between each file (cooldown-every=1, cooldown-secs=1)
    // so the dispatcher has a deterministic window to inject a conflicting High scan job.
    let low_verify = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path.clone(),
            catalog_id: Some(cat_id.clone()),
            host_id: "e2e-test-host".to_string(),
            op_type: "verify".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&[
                "verify",
                "hdd_archive",
                "--cooldown-every",
                "1",
                "--cooldown-secs",
                "1",
            ]),
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("hdd_archive", LockMode::Shared),
            ],
        })
        .unwrap();

    // Start the real verify worker process directly so it is Running before we launch `jobs run`.
    let mut verify_child = Command::new(wingpv_bin())
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--job-id",
            &low_verify.job_id,
            "--no-pager",
            "--no-color",
            "--quiet",
            "verify",
            "hdd_archive",
            "--cooldown-every",
            "1",
            "--cooldown-secs",
            "1",
        ])
        .spawn()
        .expect("spawn verify worker");

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(Some(j)) = jobs_db.get_job(&low_verify.job_id) {
            if j.state == JobState::Running {
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        jobs_db.get_job(&low_verify.job_id).unwrap().unwrap().state,
        JobState::Running,
        "verify worker must reach Running state"
    );

    // Enqueue a conflicting High scan job on hdd_archive.
    let high_scan = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "hdd_archive"]),
            priority: JobPriority::High,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("hdd_archive", LockMode::Exclusive),
            ],
        })
        .unwrap();

    // Run dispatcher until queue drains (preempts verify -> runs high_scan -> requeues & finishes verify).
    let report = vault.run_json(&["jobs", "run", "--interval-ms", "100"]);
    let _ = verify_child.wait();

    assert!(
        report["preempted"].as_u64().unwrap_or(0) >= 1,
        "expected verify to be preempted: {report}"
    );
    assert!(
        report["requeued"].as_u64().unwrap_or(0) >= 1,
        "expected verify to be auto-requeued: {report}"
    );
    assert_eq!(
        jobs_db.get_job(&high_scan.job_id).unwrap().unwrap().state,
        JobState::Completed
    );
    assert_eq!(
        jobs_db.get_job(&low_verify.job_id).unwrap().unwrap().state,
        JobState::Completed
    );
    let attempts = jobs_db.list_attempts(&low_verify.job_id).unwrap();
    assert_eq!(
        attempts.len(),
        2,
        "verify should have run 2 attempts (preempted then resumed): {attempts:?}"
    );
}

#[test]
fn jobs_run_never_auto_requeues_user_paused_job() {
    let vault = TestVault::new("jobs-run-preserves-user-pause");
    vault.write_file("ssd_hot", "2026/2026_04_01/IMG_0001.JPG", b"dummy-jpg-1");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let user_paused = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("ssd_hot", LockMode::Exclusive),
            ],
        })
        .unwrap();
    let (att, guard) = jobs_db
        .start_attempt(&user_paused.job_id, std::process::id(), &lock_dir)
        .unwrap();
    jobs_db
        .request_control(&user_paused.job_id, ControlRequest::Pause, Some(PauseReason::User))
        .unwrap();
    jobs_db
        .finish_attempt_and_transition(
            &user_paused.job_id,
            &att.attempt_id,
            JobState::Paused,
            Some(PauseReason::User),
            Some(0),
            Some("paused by user"),
            None,
        )
        .unwrap();
    drop(guard);

    let report = vault.run_json(&["jobs", "run"]);
    assert_eq!(report["requeued"], 0);
    assert_eq!(report["dispatched"], 0);
    let after = jobs_db.get_job(&user_paused.job_id).unwrap().unwrap();
    assert_eq!(after.state, JobState::Paused);
    assert_eq!(after.pause_reason, Some(PauseReason::User));
}

#[test]
fn worker_adoption_rejects_different_target_argv_and_preserves_queued_row() {
    let vault = TestVault::new("worker-adoption-argv-mismatch");
    vault.write_file("ssd_hot", "2026/2026_05_01/IMG_0001.JPG", b"hot-1");
    vault.write_file("ssd_warm", "2026/2026_05_02/IMG_0002.JPG", b"warm-2");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let queued = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("ssd_hot", LockMode::Exclusive),
            ],
        })
        .unwrap();

    // Same op_type (`scan`) targeting `ssd_warm` instead of `ssd_hot` must fail closed.
    let out = vault.run(&["--job-id", &queued.job_id, "scan", "ssd_warm"]);
    assert!(
        !out.status.success(),
        "adopting scan ssd_hot job to run scan ssd_warm must fail closed"
    );
    assert_eq!(
        jobs_db.get_job(&queued.job_id).unwrap().unwrap().state,
        JobState::Queued
    );
}

#[test]
fn adopted_backup_uses_job_op_group_id_and_blocks_on_pending_journal() {
    let vault = TestVault::new("adopted-op-group-id-sync");
    vault.write_file("hdd_archive", "2026/2026_05_03/IMG_0001.JPG", b"bak-1");
    vault.run_ok(&["scan", "hdd_archive"]);

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let j_bak = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path.clone(),
            catalog_id: Some(cat_id.clone()),
            host_id: "e2e-test-host".to_string(),
            op_type: "backup".to_string(),
            op_group_id: Some("review-group".to_string()),
            args_json: queued_args_json(&["backup", "--to", "nas_backup"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("hdd_archive", LockMode::Shared),
                storage_resource("nas_backup", LockMode::Exclusive),
            ],
        })
        .unwrap();

    let report = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(report["dispatched"], 1);
    assert_eq!(
        jobs_db.get_job(&j_bak.job_id).unwrap().unwrap().state,
        JobState::Completed
    );

    let conn = rusqlite::Connection::open_with_flags(
        &vault.db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open catalog read-only");
    let group_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM journal_history WHERE op_group_id = 'review-group'",
            [],
            |r| r.get(0),
        )
        .expect("query journal_history");
    assert!(
        group_count >= 1,
        "expected adopted backup journal entries to use op_group_id 'review-group', got {group_count}"
    );
    drop(conn);

    // Leaving a pending Planned entry for the same op_group_id must block re-dispatch.
    let db = Database::open(&vault.db_path).expect("open catalog");
    db.insert_journal_entry(&wing_photovault_db::JournalEntryInput::new(
        "review-group",
        wing_photovault_db::JournalOpType::Backup,
        wing_photovault_db::JournalState::Planned,
    ))
    .expect("insert planned journal");
    drop(db);

    let j_blocked = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "backup".to_string(),
            op_group_id: Some("review-group".to_string()),
            args_json: queued_args_json(&["backup", "--to", "nas_backup"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("hdd_archive", LockMode::Shared),
                storage_resource("nas_backup", LockMode::Exclusive),
            ],
        })
        .unwrap();
    let rep2 = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(rep2["blocked"], 1);
    assert_eq!(
        jobs_db.get_job(&j_blocked.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );
}

#[test]
fn rejected_unknown_job_id_does_not_register_new_host() {
    let vault = TestVault::new("unknown-job-id-no-host-write");
    vault.write_file("ssd_hot", "2026/2026_05_04/IMG_0001.JPG", b"hot-1");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let _jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");

    let cfg_text = fs::read_to_string(&vault.config_path).unwrap();
    let updated_cfg = cfg_text.replace("e2e-test-host", "unregistered-adopt-host");
    assert_ne!(cfg_text, updated_cfg);
    fs::write(&vault.config_path, updated_cfg).unwrap();

    let out = vault.run(&["--job-id", "unknown-job-id", "scan", "ssd_hot"]);
    assert!(!out.status.success(), "unknown --job-id must fail");

    let conn = rusqlite::Connection::open_with_flags(
        &vault.db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open catalog read-only");
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hosts WHERE id = 'unregistered-adopt-host'",
            [],
            |r| r.get(0),
        )
        .expect("query hosts");
    assert_eq!(
        count, 0,
        "rejected --job-id adoption must not register host row in catalog DB"
    );
}

#[test]
fn foreground_verify_with_resumable_args_is_preempted_and_auto_resumed() {
    let vault = TestVault::new("fg-verify-preempted-resumed");
    for i in 0..3 {
        vault.write_file(
            "hdd_archive",
            &format!("2026/2026_05_05/IMG_{i:04}.JPG"),
            format!("fg-payload-{i}").as_bytes(),
        );
    }
    vault.run_ok(&["scan", "hdd_archive"]);

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    // Start a normal foreground verify (NO --job-id) with cooldown so it stays Running briefly.
    let mut fg_child = Command::new(wingpv_bin())
        .args([
            "--config",
            vault.config_path.to_str().unwrap(),
            "--no-pager",
            "--no-color",
            "--quiet",
            "verify",
            "hdd_archive",
            "--cooldown-every",
            "1",
            "--cooldown-secs",
            "1",
        ])
        .spawn()
        .expect("spawn foreground verify");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fg_job_id = None;
    while Instant::now() < deadline {
        if let Ok(list) = jobs_db.list_jobs(&wing_photovault_db::JobFilter::default()) {
            if let Some(j) = list
                .iter()
                .find(|j| j.op_type == "verify" && j.state == JobState::Running)
            {
                fg_job_id = Some(j.job_id.clone());
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    let fg_job_id = fg_job_id.expect("foreground verify must enter Running");

    let high_scan = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "hdd_archive"]),
            priority: JobPriority::High,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("hdd_archive", LockMode::Exclusive),
            ],
        })
        .unwrap();

    let report = vault.run_json(&["jobs", "run", "--interval-ms", "100"]);
    let _ = fg_child.wait();

    assert_eq!(
        report["preempted"], 1,
        "foreground verify with QueuedJobArgs should be safely preempted: {report}"
    );
    assert_eq!(
        report["requeued"], 1,
        "preempted foreground verify should be auto-requeued: {report}"
    );
    assert_eq!(
        jobs_db.get_job(&fg_job_id).unwrap().unwrap().state,
        JobState::Completed
    );
    assert_eq!(
        jobs_db.get_job(&high_scan.job_id).unwrap().unwrap().state,
        JobState::Completed
    );
}

#[test]
fn non_resumable_job_without_queued_args_is_never_preempted() {
    let vault = TestVault::new("legacy-verify-not-preempted");
    vault.write_file("hdd_archive", "2026/2026_05_05/IMG_0001.JPG", b"legacy-payload");
    vault.run_ok(&["scan", "hdd_archive"]);

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);
    let lock_dir = wing_photovault_core::safety_lock::SafetyLockDir::for_catalog_db(&vault.db_path)
        .expect("lock dir");

    let legacy = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path.clone(),
            catalog_id: Some(cat_id.clone()),
            host_id: "e2e-test-host".to_string(),
            op_type: "verify".to_string(),
            op_group_id: None,
            args_json: r#"{"storage":"hdd_archive"}"#.to_string(),
            priority: JobPriority::Low,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("hdd_archive", LockMode::Shared),
            ],
        })
        .unwrap();
    assert!(!legacy.resumable);
    let (att, guard) = jobs_db
        .start_attempt(&legacy.job_id, std::process::id(), &lock_dir)
        .unwrap();

    let high_scan = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "hdd_archive"]),
            priority: JobPriority::High,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("hdd_archive", LockMode::Exclusive),
            ],
        })
        .unwrap();

    let report = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(
        report["preempted"], 0,
        "legacy verify without QueuedJobArgs must never be preempted: {report}"
    );
    assert_eq!(
        jobs_db.get_job(&legacy.job_id).unwrap().unwrap().state,
        JobState::Running
    );
    assert_eq!(
        jobs_db.get_job(&high_scan.job_id).unwrap().unwrap().state,
        JobState::Queued
    );

    jobs_db
        .finish_attempt_and_transition(
            &legacy.job_id,
            &att.attempt_id,
            JobState::Completed,
            None,
            Some(0),
            None,
            None,
        )
        .unwrap();
    drop(guard);
}

#[test]
fn jobs_run_once_blocks_invalid_cli_option_without_respawning() {
    let vault = TestVault::new("jobs-run-once-blocks-exit-2");
    vault.write_file("ssd_hot", "2026/2026_05_06/IMG_0001.JPG", b"hot-1");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let bad = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot", "--unknown-option"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("ssd_hot", LockMode::Exclusive),
            ],
        })
        .unwrap();

    let r1 = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(r1["dispatched"], 1, "first run spawns worker: {r1}");
    assert_eq!(r1["blocked"], 1, "exit code 2 must block job: {r1}");
    assert_eq!(
        jobs_db.get_job(&bad.job_id).unwrap().unwrap().state,
        JobState::Blocked
    );

    let r2 = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(r2["dispatched"], 0, "blocked job must not respawn: {r2}");
}

#[test]
fn broken_preempted_job_is_blocked_without_starving_healthy_queued_job() {
    let vault = TestVault::new("broken-preempted-no-starvation");
    vault.write_file("ssd_hot", "2026/2026_05_07/IMG_0001.JPG", b"hot-1");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let stale_preempted = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path.clone(),
            catalog_id: Some("old-restored-catalog-id".to_string()),
            host_id: "e2e-test-host".to_string(),
            op_type: "verify".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["verify", "ssd_hot"]),
            priority: JobPriority::High,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("ssd_hot", LockMode::Shared),
            ],
        })
        .unwrap();
    let (att, guard) = jobs_db
        .start_attempt(&stale_preempted.job_id, std::process::id(), &lock_dir)
        .unwrap();
    jobs_db
        .request_control(
            &stale_preempted.job_id,
            ControlRequest::Pause,
            Some(PauseReason::Preempted),
        )
        .unwrap();
    jobs_db
        .finish_attempt_and_transition(
            &stale_preempted.job_id,
            &att.attempt_id,
            JobState::Paused,
            Some(PauseReason::Preempted),
            Some(0),
            None,
            None,
        )
        .unwrap();
    drop(guard);

    let healthy = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("ssd_hot", LockMode::Exclusive),
            ],
        })
        .unwrap();

    let report = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(report["blocked"], 1, "stale preempted must be blocked: {report}");
    assert_eq!(report["dispatched"], 1, "healthy queued must proceed: {report}");
    assert_eq!(
        jobs_db
            .get_job(&stale_preempted.job_id)
            .unwrap()
            .unwrap()
            .state,
        JobState::Blocked
    );
    assert_eq!(
        jobs_db.get_job(&healthy.job_id).unwrap().unwrap().state,
        JobState::Completed
    );
}

#[test]
fn jobs_run_once_adopts_and_completes_empty_move_without_respawning() {
    let vault = TestVault::new("jobs-run-empty-move");
    vault.write_file("ssd_hot", "2026/2026_01_01/IMG_0001.JPG", b"hot-1");
    vault.run_ok(&["scan", "ssd_hot"]);

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let empty_move = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "move".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&[
                "move",
                "ssd_hot:/2026/2026_12_06",
                "--to",
                "ssd_warm",
                "--yes",
            ]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Manual,
            resources: vec![
                catalog_resource(),
                storage_resource("ssd_hot", LockMode::Exclusive),
                storage_resource("ssd_warm", LockMode::Exclusive),
            ],
        })
        .unwrap();

    let r1 = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(r1["dispatched"], 1, "expected 1 dispatched: {r1}");
    assert_eq!(r1["blocked"], 0, "empty move should complete, not block: {r1}");
    let after = jobs_db.get_job(&empty_move.job_id).unwrap().unwrap();
    assert_eq!(after.state, JobState::Completed);

    let r2 = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(r2["dispatched"], 0, "completed job must not respawn: {r2}");
}

#[test]
fn jobs_run_rejects_missing_storage_declaration_and_weaker_lock_mode() {
    let vault = TestVault::new("jobs-run-invalid-resources");
    vault.write_file("ssd_hot", "2026/2026_05_08/IMG_0001.JPG", b"hot-1");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    // 1. Catalog(Shared) only (0 declared storages): dispatcher blocks before spawning, and
    //    direct `--job-id` invocation also rejects.
    let no_storage = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path.clone(),
            catalog_id: Some(cat_id.clone()),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![catalog_resource()],
        })
        .unwrap();

    let direct = vault.run(&["--job-id", &no_storage.job_id, "scan", "ssd_hot"]);
    assert!(
        !direct.status.success(),
        "direct adoption with 0 declared storages must fail closed"
    );
    let after_direct = jobs_db.get_job(&no_storage.job_id).unwrap().unwrap();
    assert_eq!(after_direct.state, JobState::Blocked);
    assert_eq!(after_direct.error_code.as_deref(), Some("INVALID_RESOURCES"));

    // Also verify dispatcher itself blocks a queued 0-storage job before spawning.
    let no_storage_dispatch = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path.clone(),
            catalog_id: Some(cat_id.clone()),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![catalog_resource()],
        })
        .unwrap();

    let r1 = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(r1["dispatched"], 0, "0-storage job must not spawn: {r1}");
    assert_eq!(r1["blocked"], 1, "0-storage job must be blocked: {r1}");
    let after_r1 = jobs_db.get_job(&no_storage_dispatch.job_id).unwrap().unwrap();
    assert_eq!(after_r1.state, JobState::Blocked);
    assert_eq!(after_r1.error_code.as_deref(), Some("INVALID_RESOURCES"));

    // 2. Storage declared as Shared when `scan` requires Exclusive: worker rejects and blocks.
    let weaker_lock = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "scan".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["scan", "ssd_hot"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("ssd_hot", LockMode::Shared),
            ],
        })
        .unwrap();

    let r2 = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(r2["dispatched"], 1, "weaker-lock job spawns worker to validate: {r2}");
    let after_weaker = jobs_db.get_job(&weaker_lock.job_id).unwrap().unwrap();
    assert_eq!(after_weaker.state, JobState::Blocked);
    assert_eq!(after_weaker.error_code.as_deref(), Some("INVALID_RESOURCES"));
}

#[test]
fn jobs_run_blocks_backup_with_omitted_from_when_dynamic_source_volume_id_mismatches() {
    let vault = TestVault::new("jobs-run-backup-dyn-src-vol");
    let rel = "2026/2026_06_01/IMG_0001.JPG";
    vault.write_file("ssd_hot", rel, b"hot-source-payload");
    fs::write(vault.ssd_hot.join(".wing-volume-id"), "VOL-SSD-HOT-ORIGINAL\n")
        .expect("write initial .wing-volume-id");
    vault.run_ok(&["scan", "ssd_hot"]);

    // Simulate a volume swap on the dynamically discovered source storage.
    fs::write(vault.ssd_hot.join(".wing-volume-id"), "VOL-SSD-HOT-SWAPPED\n")
        .expect("swap .wing-volume-id");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
    let cat_path = canonical_path_str(&vault.db_path);
    let cat_id = catalog_id_for(&vault.db_path);

    let job = jobs_db
        .create_job(&NewJobInput {
            catalog_path: cat_path,
            catalog_id: Some(cat_id),
            host_id: "e2e-test-host".to_string(),
            op_type: "backup".to_string(),
            op_group_id: None,
            args_json: queued_args_json(&["backup", "--to", "nas_backup"]),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Auto,
            resources: vec![
                catalog_resource(),
                storage_resource("nas_backup", LockMode::Exclusive),
            ],
        })
        .unwrap();

    let report = vault.run_json(&["jobs", "run", "--once"]);
    assert_eq!(report["dispatched"], 1, "worker spawned: {report}");

    let after = jobs_db.get_job(&job.job_id).unwrap().unwrap();
    assert_eq!(after.state, JobState::Blocked);
    assert_eq!(after.error_code.as_deref(), Some("PRECHECK_FAILED"));
    assert!(
        !vault.nas_backup.join(rel).exists(),
        "swapped dynamic backup source must not be copied to destination"
    );
}

#[test]
fn jobs_run_rejects_multi_destination_backup_and_multi_batch_move_before_first_write() {
    // Subcase A: multi-destination backup (`backup` without `--to` with 2 distinct domains)
    {
        let vault = TestVault::new("jobs-run-multi-dst-backup");
        let nas_backup_2 = vault.root_dir.join("nas_backup_2");
        fs::create_dir_all(&nas_backup_2).unwrap();
        let extra_cfg = format!(
            r#"
[[storages]]
id = "nas_backup_2"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-managed-2"
"#,
            nas_backup_2.display()
        );
        let mut cfg_text = fs::read_to_string(&vault.config_path).unwrap();
        cfg_text.push_str(&extra_cfg);
        fs::write(&vault.config_path, cfg_text).unwrap();

        let rel = "2026/2026_06_02/IMG_0002.JPG";
        vault.write_file("ssd_hot", rel, b"hot-multi-backup");
        vault.run_ok(&["scan", "ssd_hot"]);

        let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
        let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
        let cat_path = canonical_path_str(&vault.db_path);
        let cat_id = catalog_id_for(&vault.db_path);

        let job = jobs_db
            .create_job(&NewJobInput {
                catalog_path: cat_path,
                catalog_id: Some(cat_id),
                host_id: "e2e-test-host".to_string(),
                op_type: "backup".to_string(),
                op_group_id: None,
                args_json: queued_args_json(&["backup"]),
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Auto,
                resources: vec![
                    catalog_resource(),
                    storage_resource("ssd_hot", LockMode::Shared),
                    storage_resource("nas_backup", LockMode::Exclusive),
                ],
            })
            .unwrap();

        let r1 = vault.run_json(&["jobs", "run", "--once"]);
        assert_eq!(r1["dispatched"], 1, "worker spawned: {r1}");
        let after = jobs_db.get_job(&job.job_id).unwrap().unwrap();
        assert_eq!(after.state, JobState::Blocked);
        assert_eq!(
            after.error_code.as_deref(),
            Some("UNSUPPORTED_MULTI_SESSION")
        );
        assert!(
            !vault.nas_backup.join(rel).exists(),
            "first backup destination must not receive writes"
        );
        assert!(
            !nas_backup_2.join(rel).exists(),
            "second undeclared backup destination must not receive writes"
        );
    }

    // Subcase B: multi-batch move (`move --older-than-days 0 --demote 1 --allow-unbacked --yes`)
    {
        let vault = TestVault::new("jobs-run-multi-batch-move");
        let rel_hot = "2026/2026_06_03/IMG_0003.JPG";
        let rel_warm = "2026/2026_06_04/IMG_0004.JPG";
        vault.write_file("ssd_hot", rel_hot, b"hot-multi-move");
        vault.write_file("ssd_warm", rel_warm, b"warm-multi-move");
        vault.run_ok(&["scan", "ssd_hot"]);
        vault.run_ok(&["scan", "ssd_warm"]);

        let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
        let jobs_db = JobsDatabase::open_or_create(&jobs_path).expect("open jobs db");
        let cat_path = canonical_path_str(&vault.db_path);
        let cat_id = catalog_id_for(&vault.db_path);

        let job = jobs_db
            .create_job(&NewJobInput {
                catalog_path: cat_path,
                catalog_id: Some(cat_id),
                host_id: "e2e-test-host".to_string(),
                op_type: "move".to_string(),
                op_group_id: None,
                args_json: queued_args_json(&[
                    "move",
                    "--older-than-days",
                    "0",
                    "--demote",
                    "1",
                    "--allow-unbacked",
                    "--yes",
                ]),
                priority: JobPriority::Normal,
                resume_policy: ResumePolicy::Manual,
                resources: vec![
                    catalog_resource(),
                    storage_resource("ssd_hot", LockMode::Exclusive),
                    storage_resource("ssd_warm", LockMode::Exclusive),
                ],
            })
            .unwrap();

        let r1 = vault.run_json(&["jobs", "run", "--once"]);
        assert_eq!(r1["dispatched"], 1, "worker spawned: {r1}");
        let after = jobs_db.get_job(&job.job_id).unwrap().unwrap();
        assert_eq!(after.state, JobState::Blocked);
        assert_eq!(
            after.error_code.as_deref(),
            Some("UNSUPPORTED_MULTI_SESSION")
        );
        assert!(
            vault.ssd_hot.join(rel_hot).exists(),
            "original hot file must remain untouched"
        );
        assert!(
            vault.ssd_warm.join(rel_warm).exists(),
            "original warm file must remain untouched"
        );
        assert!(
            !vault.hdd_archive.join(rel_warm).exists(),
            "hdd_archive must not receive writes from rejected multi-batch move"
        );
    }
}
