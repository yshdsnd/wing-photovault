use super::*;
use tempfile::tempdir;

#[test]
fn canonical_order_deduplicates_and_upgrades_to_exclusive() {
    let mut req = LockRequest::new()
        .with_storage("z_nas", LockMode::Shared)
        .with_storage("a_nvme", LockMode::Exclusive)
        .with_storage("z_nas", LockMode::Exclusive)
        .with_catalog(LockMode::Shared)
        .with_catalog(LockMode::Exclusive)
        .with_attempt("attempt-1");
    req.add_storage("m_hdd", LockMode::Shared);

    let entries = req.canonical_entries();
    assert_eq!(
        entries,
        vec![
            (LockResource::Catalog, LockMode::Exclusive),
            (LockResource::Storage("a_nvme".into()), LockMode::Exclusive),
            (LockResource::Storage("m_hdd".into()), LockMode::Shared),
            (LockResource::Storage("z_nas".into()), LockMode::Exclusive),
            (LockResource::Attempt("attempt-1".into()), LockMode::Exclusive),
        ]
    );
}

#[test]
fn empty_request_does_not_create_lock_directory() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();

    let guard = lock_dir.try_acquire(&LockRequest::new()).unwrap();
    assert!(guard.is_empty());
    assert!(!lock_dir.path().exists());
}

#[test]
fn shared_and_exclusive_lock_matrix_matches_adr_0013() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();

    // verify(HDD: S) + import(NVMe: X) => parallel OK
    let verify_req = LockRequest::new()
        .with_catalog(LockMode::Shared)
        .with_storage("hdd_archive", LockMode::Shared);
    let import_req = LockRequest::new()
        .with_catalog(LockMode::Shared)
        .with_storage("nvme_hot", LockMode::Exclusive);

    let verify_guard = lock_dir.try_acquire(&verify_req).unwrap();
    let import_guard = lock_dir.try_acquire(&import_req).unwrap();

    // move(HDD: X) while verify(HDD: S) is held => Busy
    let move_req = LockRequest::new()
        .with_catalog(LockMode::Shared)
        .with_storage("hdd_archive", LockMode::Exclusive)
        .with_storage("ssd_warm", LockMode::Exclusive);
    let err = lock_dir.try_acquire(&move_req).unwrap_err();
    assert!(matches!(
        err,
        CoreError::LockBusy { ref resource, .. } if resource == "storage:hdd_archive"
    ));

    // Rollback check: ssd_warm must NOT remain locked after move_req failed on hdd_archive.
    let warm_req = LockRequest::new()
        .with_catalog(LockMode::Shared)
        .with_storage("ssd_warm", LockMode::Exclusive);
    let _warm_guard = lock_dir.try_acquire(&warm_req).unwrap();

    // db restore (Catalog: X) while catalog Shared is held => Busy
    let restore_req = LockRequest::new().with_catalog(LockMode::Exclusive);
    let err = lock_dir.try_acquire(&restore_req).unwrap_err();
    assert!(matches!(
        err,
        CoreError::LockBusy { ref resource, .. } if resource == "catalog"
    ));

    // Release all guards => db restore now succeeds, and lock files remain (never unlinked).
    drop(_warm_guard);
    drop(import_guard);
    drop(verify_guard);

    let restore_guard = lock_dir.try_acquire(&restore_req).unwrap();
    assert!(lock_dir
        .lock_file_path(&LockResource::Storage("hdd_archive".into()))
        .exists());
    drop(restore_guard);
}

#[test]
fn reverse_order_conflict_rolls_back_earlier_locks() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();

    // Hold lock on z_nas first.
    let holder = lock_dir
        .try_acquire(&LockRequest::new().with_storage("z_nas", LockMode::Exclusive))
        .unwrap();

    // Request [a_nvme, z_nas] -> acquires a_nvme, fails on z_nas, must roll back a_nvme.
    let both = LockRequest::new()
        .with_storage("z_nas", LockMode::Exclusive)
        .with_storage("a_nvme", LockMode::Exclusive);
    assert!(matches!(
        lock_dir.try_acquire(&both),
        Err(CoreError::LockBusy { ref resource, .. }) if resource == "storage:z_nas"
    ));

    // a_nvme must be free now.
    let _nvme = lock_dir
        .try_acquire(&LockRequest::new().with_storage("a_nvme", LockMode::Exclusive))
        .unwrap();
    drop(holder);
}

#[test]
fn attempt_liveness_probe_tracks_lock_lifetime_without_creating_missing_files() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();

    // Non-existent attempt file => false and does not create directory.
    assert!(!lock_dir.is_attempt_alive("att-1").unwrap());
    assert!(!lock_dir.path().exists());

    let guard = lock_dir
        .try_acquire(&LockRequest::new().with_attempt("att-1"))
        .unwrap();
    assert!(lock_dir.is_attempt_alive("att-1").unwrap());

    drop(guard);
    assert!(!lock_dir.is_attempt_alive("att-1").unwrap());
}

#[test]
fn lock_file_names_prevent_case_collision_and_path_traversal() {
    let upper = LockResource::Storage("NAS_A".into()).lock_file_name();
    let lower = LockResource::Storage("nas_a".into()).lock_file_name();
    assert_ne!(upper, lower);

    let traversal = LockResource::Storage("../escape/../../etc".into()).lock_file_name();
    assert!(!traversal.contains('/'));
    assert!(!traversal.contains('\\'));
    assert!(!traversal.contains(".."));
}

#[test]
fn symlink_and_real_catalog_db_paths_share_same_lock_dir_and_conflict() {
    let dir = tempdir().unwrap();
    let real_dir = dir.path().join("real");
    let alias_dir = dir.path().join("alias");
    fs::create_dir_all(&real_dir).unwrap();
    fs::create_dir_all(&alias_dir).unwrap();

    let real_db = real_dir.join("catalog.db");
    fs::write(&real_db, b"").unwrap();
    let link_db = alias_dir.join("linked_name.db");

    #[cfg(unix)]
    let link_res = std::os::unix::fs::symlink(&real_db, &link_db);
    #[cfg(windows)]
    let link_res = std::os::windows::fs::symlink_file(&real_db, &link_db);

    match link_res {
        Ok(()) => {
            let real_lock_dir = SafetyLockDir::for_catalog_db(&real_db).unwrap();
            let link_lock_dir = SafetyLockDir::for_catalog_db(&link_db).unwrap();
            assert_eq!(real_lock_dir, link_lock_dir);

            let req = LockRequest::new().with_catalog(LockMode::Exclusive);
            let _guard = real_lock_dir.try_acquire(&req).unwrap();
            assert!(matches!(
                link_lock_dir.try_acquire(&req),
                Err(CoreError::LockBusy { ref resource, .. }) if resource == "catalog"
            ));
        }
        Err(err) if cfg!(windows) && err.raw_os_error() == Some(1314) => {
            // Windows without Developer Mode / SeCreateSymbolicLinkPrivilege:
            // fall back to testing directory junction alias to the real DB directory.
            let junction_dir = dir.path().join("junction_dir");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction_dir)
                .arg(&real_dir)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
            let via_junction = junction_dir.join("catalog.db");
            let real_lock_dir = SafetyLockDir::for_catalog_db(&real_db).unwrap();
            let junc_lock_dir = SafetyLockDir::for_catalog_db(&via_junction).unwrap();
            assert_eq!(real_lock_dir, junc_lock_dir);

            let req = LockRequest::new().with_catalog(LockMode::Exclusive);
            let _guard = real_lock_dir.try_acquire(&req).unwrap();
            assert!(matches!(
                junc_lock_dir.try_acquire(&req),
                Err(CoreError::LockBusy { ref resource, .. }) if resource == "catalog"
            ));
        }
        Err(err) => panic!("failed to create symlink for test: {err}"),
    }
}

#[test]
fn daemon_lock_enforces_single_instance_independently_of_catalog_and_storage() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("catalog.db");
    let lock_dir = SafetyLockDir::for_catalog_db(&db_path).unwrap();

    assert!(!lock_dir.is_daemon_alive().unwrap());
    assert!(!lock_dir.path().exists());

    let daemon_guard = lock_dir
        .try_acquire(&LockRequest::new().with_daemon())
        .unwrap();
    assert!(lock_dir.is_daemon_alive().unwrap());

    // Second daemon fails closed with LockBusy.
    let err = lock_dir
        .try_acquire(&LockRequest::new().with_daemon())
        .unwrap_err();
    assert!(matches!(
        err,
        CoreError::LockBusy { ref resource, .. } if resource == "daemon"
    ));

    // Daemon lock never blocks Catalog or Storage locks.
    let _worker = lock_dir
        .try_acquire(
            &LockRequest::new()
                .with_catalog(LockMode::Exclusive)
                .with_storage("ssd_hot", LockMode::Exclusive),
        )
        .unwrap();

    drop(daemon_guard);
    assert!(!lock_dir.is_daemon_alive().unwrap());

    // Re-acquiring succeeds after release.
    let _daemon_again = lock_dir
        .try_acquire(&LockRequest::new().with_daemon())
        .unwrap();
    assert!(lock_dir.is_daemon_alive().unwrap());
}
