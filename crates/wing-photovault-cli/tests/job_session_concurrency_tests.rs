mod common;

use std::fs;

use common::TestVault;
use wing_photovault_core::safety_lock::{LockMode, LockRequest, SafetyLockDir};
use wing_photovault_db::JobsDatabase;

#[test]
fn verify_shared_blocks_move_exclusive_on_same_storage() {
    let vault = TestVault::new("verify-vs-move");
    vault.write_file("hdd_archive", "2026/2026_01_01/IMG_0001.JPG", b"dummy-jpg-1");
    vault.run_ok(&["scan", "hdd_archive"]);
    vault.run_ok(&["backup", "--to", "nas_backup"]);

    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let _verify_guard = lock_dir
        .try_acquire(
            &LockRequest::new()
                .with_catalog(LockMode::Shared)
                .with_storage("hdd_archive", LockMode::Shared),
        )
        .expect("acquire simulated verify lock");

    let out = vault.run(&[
        "move",
        "hdd_archive:2026/2026_01_01",
        "--to",
        "ssd_warm",
        "--yes",
    ]);
    assert!(
        !out.status.success(),
        "move must fail while hdd_archive has a Shared lock"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("lock") || stderr.contains("busy"),
        "expected lock conflict message in stderr, got: {stderr}"
    );
}

#[test]
fn scan_exclusive_blocks_import_exclusive_on_same_storage() {
    let vault = TestVault::new("scan-vs-import");
    let src_file = vault.import_src.join("IMG_1001.JPG");
    fs::write(&src_file, b"import-payload-1001").unwrap();

    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let _scan_guard = lock_dir
        .try_acquire(
            &LockRequest::new()
                .with_catalog(LockMode::Shared)
                .with_storage("ssd_hot", LockMode::Exclusive),
        )
        .expect("acquire simulated scan lock");

    let out = vault.run(&[
        "import",
        vault.import_src.to_str().unwrap(),
        "--to",
        "ssd_hot",
    ]);
    assert!(
        !out.status.success(),
        "import must fail while ssd_hot has an Exclusive lock"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("lock") || stderr.contains("busy"),
        "expected lock conflict message in stderr, got: {stderr}"
    );
}

#[test]
fn verify_on_hdd_allows_concurrent_import_to_nvme() {
    let vault = TestVault::new("verify-hdd-vs-import-nvme");
    let src_file = vault.import_src.join("IMG_2001.JPG");
    fs::write(&src_file, b"import-payload-2001").unwrap();

    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let _verify_guard = lock_dir
        .try_acquire(
            &LockRequest::new()
                .with_catalog(LockMode::Shared)
                .with_storage("hdd_archive", LockMode::Shared),
        )
        .expect("acquire simulated verify lock on hdd_archive");

    let stdout = vault.run_ok(&[
        "import",
        vault.import_src.to_str().unwrap(),
        "--to",
        "ssd_hot",
    ]);
    assert!(
        !stdout.is_empty() || vault.ssd_hot.exists(),
        "import to ssd_hot should succeed while hdd_archive verify holds lock"
    );

    let jobs_json = vault.run_json(&["jobs", "--all"]);
    let jobs = jobs_json.as_array().expect("jobs list json array");
    assert!(
        jobs.iter()
            .any(|j| j["op_type"] == "import" && j["state"] == "completed"),
        "expected completed import job in jobs list, got: {jobs_json}"
    );
}

#[test]
fn catalog_shared_blocks_db_restore_but_allows_dry_run() {
    let vault = TestVault::new("catalog-shared-vs-restore");
    let snap_path = vault.root_dir.join("snapshot.db");
    vault.run_ok(&["db", "backup", snap_path.to_str().unwrap()]);
    assert!(snap_path.is_file());

    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let _active_guard = lock_dir
        .try_acquire(&LockRequest::new().with_catalog(LockMode::Shared))
        .expect("acquire simulated catalog shared lock");

    let restore_fail = vault.run(&["db", "restore", snap_path.to_str().unwrap()]);
    assert!(
        !restore_fail.status.success(),
        "db restore must fail while catalog shared lock is held"
    );
    let stderr = String::from_utf8_lossy(&restore_fail.stderr);
    assert!(
        stderr.contains("lock") || stderr.contains("busy"),
        "expected lock conflict message in stderr, got: {stderr}"
    );

    vault.run_ok(&["db", "restore", snap_path.to_str().unwrap(), "--dry-run"]);
}

#[test]
fn dry_run_never_creates_jobs_db_or_locks_and_reads_bypass_active_locks() {
    let vault = TestVault::new("readonly-and-dry-run");
    vault.write_file("ssd_hot", "2026/2026_02_02/IMG_3001.JPG", b"dummy-jpg-3001");

    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    assert!(!jobs_path.exists());
    assert!(!lock_dir.path().exists());

    // Dry-run mutating commands must not create jobs.db or .locks/.
    vault.run_ok(&["verify", "--dry-run"]);
    vault.run_ok(&["backup", "--to", "nas_backup", "--dry-run"]);
    vault.run_ok(&["move", "ssd_hot:2026/2026_02_02", "--to", "ssd_warm", "--dry-run"]);
    vault.run_ok(&["stats"]);
    vault.run_ok(&["find"]);
    vault.run_ok(&["check"]);
    vault.run_ok(&["db", "status"]);
    assert!(!jobs_path.exists(), "dry-run/read-only must not create jobs.db");
    assert!(
        !lock_dir.path().exists(),
        "dry-run/read-only must not create .locks dir"
    );

    // Hold Catalog(Shared) + Storage(ssd_hot, Exclusive) and verify read-only/dry-run still succeed.
    let _active_guard = lock_dir
        .try_acquire(
            &LockRequest::new()
                .with_catalog(LockMode::Shared)
                .with_storage("ssd_hot", LockMode::Exclusive),
        )
        .expect("acquire simulated active lock");

    vault.run_ok(&["stats"]);
    vault.run_ok(&["find"]);
    vault.run_ok(&["check"]);
    vault.run_ok(&["db", "status"]);
    vault.run_ok(&["verify", "--dry-run"]);
    vault.run_ok(&["backup", "--to", "nas_backup", "--dry-run"]);
    vault.run_ok(&["move", "ssd_hot:2026/2026_02_02", "--to", "ssd_warm", "--dry-run"]);
}

#[test]
fn foreground_scan_and_verify_record_completed_jobs_in_jobs_list() {
    let vault = TestVault::new("scan-and-verify-jobs");
    vault.write_file("ssd_hot", "2026/2026_03_03/IMG_4001.JPG", b"dummy-jpg-4001");

    vault.run_ok(&["scan", "ssd_hot"]);
    vault.run_ok(&["verify", "ssd_hot"]);

    let jobs_json = vault.run_json(&["jobs", "--all"]);
    let jobs = jobs_json.as_array().expect("jobs list json array");
    assert!(
        jobs.iter()
            .any(|j| j["op_type"] == "scan" && j["state"] == "completed"),
        "expected completed scan job, got: {jobs_json}"
    );
    assert!(
        jobs.iter()
            .any(|j| j["op_type"] == "verify" && j["state"] == "completed"),
        "expected completed verify job, got: {jobs_json}"
    );
}

#[test]
fn catalog_exclusive_blocks_scan_before_registering_new_host() {
    let vault = TestVault::new("catalog-excl-vs-new-host");
    vault.write_file("ssd_hot", "2026/2026_04_04/IMG_5001.JPG", b"dummy-jpg-5001");

    // Change host.id in config to an unregistered host ID.
    let cfg_text = fs::read_to_string(&vault.config_path).unwrap();
    let updated_cfg = cfg_text.replace("e2e-test-host", "unregistered-host-xyz");
    assert_ne!(cfg_text, updated_cfg);
    fs::write(&vault.config_path, updated_cfg).unwrap();

    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let _excl_guard = lock_dir
        .try_acquire(&LockRequest::new().with_catalog(LockMode::Exclusive))
        .expect("acquire catalog exclusive lock");

    let out = vault.run(&["scan", "ssd_hot"]);
    assert!(
        !out.status.success(),
        "scan must fail while catalog exclusive lock is held"
    );

    let conn = rusqlite::Connection::open_with_flags(
        &vault.db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open catalog read-only");
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hosts WHERE id = 'unregistered-host-xyz'",
            [],
            |r| r.get(0),
        )
        .expect("query hosts");
    assert_eq!(
        count, 0,
        "scan must not register host row when Catalog(Exclusive) blocks startup"
    );
}

#[test]
fn scan_ten_files_records_final_progress_done_equal_to_ten() {
    let vault = TestVault::new("scan-final-progress");
    for i in 0..10 {
        vault.write_file(
            "ssd_hot",
            &format!("2026/2026_05_05/IMG_{i:04}.JPG"),
            format!("dummy-jpg-payload-{i}").as_bytes(),
        );
    }

    vault.run_ok(&["scan", "ssd_hot"]);

    let jobs_json = vault.run_json(&["jobs", "--all"]);
    let jobs = jobs_json.as_array().expect("jobs json array");
    let scan_job = jobs
        .iter()
        .find(|j| j["op_type"] == "scan")
        .expect("scan job row");
    assert_eq!(scan_job["state"], "completed");
    assert_eq!(
        scan_job["progress_done"], 10,
        "final progress_done must reflect all 10 scanned files, got: {scan_job}"
    );
}

#[test]
fn backup_without_from_persists_discovered_source_and_resume_validates_it() {
    let vault = TestVault::new("backup-auto-source-resources");
    vault.write_file("hdd_archive", "2026/2026_06_06/IMG_6001.JPG", b"dummy-jpg-6001");
    vault.run_ok(&["scan", "hdd_archive"]);
    vault.run_ok(&["backup", "--to", "nas_backup"]);

    let jobs_json = vault.run_json(&["jobs", "--all"]);
    let jobs = jobs_json.as_array().expect("jobs json array");
    let backup_job = jobs
        .iter()
        .find(|j| j["op_type"] == "backup")
        .expect("backup job row");
    let resources = backup_job["resources"]
        .as_array()
        .expect("backup resources array");
    assert!(
        resources.iter().any(|r| r["kind"] == "storage"
            && r["id"] == "hdd_archive"
            && r["mode"] == "shared"),
        "backup without --from must persist discovered source hdd_archive (shared), got: {resources:?}"
    );

    // Build a paused backup job carrying the same persisted resources and verify `jobs resume`
    // rejects it once hdd_archive goes offline.
    let jobs_path = JobsDatabase::default_path_for_catalog(&vault.db_path);
    let jobs_db = JobsDatabase::open_existing(&jobs_path).expect("open jobs db");
    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let source_job_id = backup_job["job_id"].as_str().expect("job_id");
    let source_job = jobs_db
        .get_job(source_job_id)
        .expect("get backup job")
        .expect("backup job");
    let paused_job = jobs_db
        .create_job(&wing_photovault_db::NewJobInput {
            catalog_path: source_job.catalog_path,
            catalog_id: source_job.catalog_id,
            host_id: source_job.host_id,
            op_type: "backup".to_string(),
            op_group_id: None,
            args_json: "{}".to_string(),
            priority: wing_photovault_db::JobPriority::Normal,
            resume_policy: wing_photovault_db::ResumePolicy::Auto,
            resources: source_job.resources,
        })
        .expect("create job");
    let (attempt, guard) = jobs_db
        .start_attempt(&paused_job.job_id, std::process::id(), &lock_dir)
        .expect("start attempt");
    jobs_db
        .request_control(
            &paused_job.job_id,
            wing_photovault_db::ControlRequest::Pause,
            Some(wing_photovault_db::PauseReason::User),
        )
        .expect("request pause");
    jobs_db
        .finish_attempt_and_transition(
            &paused_job.job_id,
            &attempt.attempt_id,
            wing_photovault_db::JobState::Paused,
            Some(wing_photovault_db::PauseReason::User),
            Some(0),
            Some("paused for test"),
            None,
        )
        .expect("pause job");
    drop(guard);

    let offline_path = vault.root_dir.join("hdd_archive_offline");
    fs::rename(&vault.hdd_archive, &offline_path).expect("take hdd_archive offline");

    let resume_out = vault.run(&["jobs", "resume", &paused_job.job_id]);
    assert!(
        !resume_out.status.success(),
        "jobs resume must fail when persisted backup source storage hdd_archive is offline"
    );
}

#[test]
fn backup_lock_busy_persists_discovered_source_and_resume_rejects_offline() {
    let vault = TestVault::new("backup-lock-busy-source-resources");
    vault.write_file("hdd_archive", "2026/2026_07_07/IMG_7001.JPG", b"dummy-jpg-7001");
    vault.run_ok(&["scan", "hdd_archive"]);

    let lock_dir = SafetyLockDir::for_catalog_db(&vault.db_path).expect("lock dir");
    let held_guard = lock_dir
        .try_acquire(&LockRequest::new().with_storage("hdd_archive", LockMode::Exclusive))
        .expect("hold hdd_archive exclusive lock");

    let backup_out = vault.run(&["backup", "--to", "nas_backup"]);
    assert!(
        !backup_out.status.success(),
        "backup without --from must fail when discovered source hdd_archive is exclusively locked"
    );

    let jobs_json = vault.run_json(&["jobs", "--all"]);
    let jobs = jobs_json.as_array().expect("jobs json array");
    let blocked_job = jobs
        .iter()
        .find(|j| j["op_type"] == "backup" && j["state"] == "blocked")
        .unwrap_or_else(|| panic!("expected blocked backup job, got: {jobs_json}"));
    let blocked_job_id = blocked_job["job_id"].as_str().expect("job_id");
    let resources = blocked_job["resources"]
        .as_array()
        .expect("blocked backup resources array");
    assert!(
        resources.iter().any(|r| r["kind"] == "storage"
            && r["id"] == "hdd_archive"
            && r["mode"] == "shared"),
        "blocked backup job must persist discovered source hdd_archive (shared), got: {resources:?}"
    );

    // Release the lock, take hdd_archive offline, and confirm `jobs resume` rejects the blocked job.
    drop(held_guard);
    let offline_path = vault.root_dir.join("hdd_archive_offline");
    fs::rename(&vault.hdd_archive, &offline_path).expect("take hdd_archive offline");

    let resume_out = vault.run(&["jobs", "resume", blocked_job_id]);
    assert!(
        !resume_out.status.success(),
        "jobs resume must reject blocked backup job when persisted source hdd_archive is offline"
    );
}


