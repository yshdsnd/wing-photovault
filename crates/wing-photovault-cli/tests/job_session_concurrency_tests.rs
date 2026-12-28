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
