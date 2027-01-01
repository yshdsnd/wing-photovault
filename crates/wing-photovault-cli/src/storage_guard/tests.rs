use super::*;
use wing_photovault_core::model::{AccessMode, MediaType, StorageStatus};
use wing_photovault_core::volume::VOLUME_ID_FILENAME;

fn mk_storage(
    id: &str,
    root: PathBuf,
    tier: StorageTier,
    access_mode: AccessMode,
    backup_mode: BackupMode,
    sealed: bool,
    volume_id: Option<&str>,
) -> StorageConfig {
    StorageConfig {
        id: id.to_string(),
        root,
        media: MediaType::Ssd,
        tier,
        access_mode,
        backup_mode,
        failure_domain: None,
        backup_domain: None,
        sealed,
        min_free_gb: None,
        volume_id: volume_id.map(str::to_string),
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }
}

#[test]
fn policy_matrix_enforces_fail_closed_constraints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();

    let hot = mk_storage("hot", root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, None);
    let ro_hot = mk_storage("ro_hot", root.clone(), StorageTier::Hot, AccessMode::ReadOnly, BackupMode::None, false, None);
    let archive = mk_storage("arch", root.clone(), StorageTier::Archive, AccessMode::Managed, BackupMode::None, false, None);
    let quar = mk_storage("quar", root.clone(), StorageTier::Quarantine, AccessMode::Managed, BackupMode::None, false, None);
    let managed_bak = mk_storage("mbak", root.clone(), StorageTier::Backup, AccessMode::Managed, BackupMode::Managed, false, None);
    let sealed_bak = mk_storage("sbak", root.clone(), StorageTier::Backup, AccessMode::Managed, BackupMode::Managed, true, None);
    let ext_bak = mk_storage("ebak", root.clone(), StorageTier::Backup, AccessMode::ReadOnly, BackupMode::External, false, None);

    // ReadSource allows all storage types
    for st in [&hot, &ro_hot, &archive, &quar, &managed_bak, &sealed_bak, &ext_bak] {
        assert!(check_storage_policy(st, StoragePolicy::ReadSource, "src").is_ok());
    }

    // ManagedWrite: allows hot, archive, quar; rejects ro_hot and all backups
    assert!(check_storage_policy(&hot, StoragePolicy::ManagedWrite, "dst").is_ok());
    assert!(check_storage_policy(&archive, StoragePolicy::ManagedWrite, "dst").is_ok());
    assert!(check_storage_policy(&quar, StoragePolicy::ManagedWrite, "dst").is_ok());
    assert!(check_storage_policy(&ro_hot, StoragePolicy::ManagedWrite, "dst").is_err());
    assert!(check_storage_policy(&managed_bak, StoragePolicy::ManagedWrite, "dst").is_err());
    assert!(check_storage_policy(&sealed_bak, StoragePolicy::ManagedWrite, "dst").is_err());
    assert!(check_storage_policy(&ext_bak, StoragePolicy::ManagedWrite, "dst").is_err());

    // MutableStorage: allows any allows_mutation() storage (including Quarantine), rejects read_only/external
    assert!(check_storage_policy(&hot, StoragePolicy::MutableStorage, "st").is_ok());
    assert!(check_storage_policy(&quar, StoragePolicy::MutableStorage, "st").is_ok());
    assert!(check_storage_policy(&ro_hot, StoragePolicy::MutableStorage, "st").is_err());
    assert!(check_storage_policy(&ext_bak, StoragePolicy::MutableStorage, "st").is_err());

    // TierMove: allows Hot/Warm/Archive managed; rejects Quarantine, Backup, ReadOnly
    assert!(check_storage_policy(&hot, StoragePolicy::TierMove, "src").is_ok());
    assert!(check_storage_policy(&archive, StoragePolicy::TierMove, "dst").is_ok());
    assert!(check_storage_policy(&quar, StoragePolicy::TierMove, "dst").is_err());
    assert!(check_storage_policy(&managed_bak, StoragePolicy::TierMove, "dst").is_err());
    assert!(check_storage_policy(&ro_hot, StoragePolicy::TierMove, "src").is_err());

    // ArchiveEvict: only Archive + allows_mutation()
    assert!(check_storage_policy(&archive, StoragePolicy::ArchiveEvict, "arch").is_ok());
    assert!(check_storage_policy(&hot, StoragePolicy::ArchiveEvict, "hot").is_err());
    assert!(check_storage_policy(&managed_bak, StoragePolicy::ArchiveEvict, "bak").is_err());

    // ConflictTarget: allows_mutation() && tier != Backup && backup_mode == None
    let hot_managed_bm = mk_storage("hot_bm", root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::Managed, false, None);
    assert!(check_storage_policy(&hot, StoragePolicy::ConflictTarget, "src").is_ok());
    assert!(check_storage_policy(&hot_managed_bm, StoragePolicy::ConflictTarget, "src").is_err());
    assert!(check_storage_policy(&managed_bak, StoragePolicy::ConflictTarget, "src").is_err());
    assert!(check_storage_policy(&ro_hot, StoragePolicy::ConflictTarget, "src").is_err());

    // BackupWrite: only Backup + Managed + !sealed
    assert!(check_storage_policy(&managed_bak, StoragePolicy::BackupWrite, "dst").is_ok());
    assert!(check_storage_policy(&sealed_bak, StoragePolicy::BackupWrite, "dst").is_err());
    assert!(check_storage_policy(&ext_bak, StoragePolicy::BackupWrite, "dst").is_err());
    assert!(check_storage_policy(&hot, StoragePolicy::BackupWrite, "dst").is_err());
}

#[test]
fn guard_storage_enforces_online_and_volume_id_from_config_or_db() {
    let dir = tempfile::tempdir().unwrap();
    let online_root = dir.path().join("online");
    std::fs::create_dir_all(&online_root).unwrap();
    let offline_root = dir.path().join("offline_missing");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host 1", "windows").unwrap();

    // 1. Offline storage is rejected even for ReadSource
    let offline_st = mk_storage("off", offline_root, StorageTier::Backup, AccessMode::ReadOnly, BackupMode::External, false, None);
    assert!(guard_storage(&db, &offline_st, StoragePolicy::ReadSource, "backup").is_err());

    // 2. Config volume_id: missing marker -> err, mismatch -> err, match -> ok
    let st_cfg_vid = mk_storage("s1", online_root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, Some("VOL-A"));
    assert!(guard_storage(&db, &st_cfg_vid, StoragePolicy::ManagedWrite, "dst").is_err());

    std::fs::write(online_root.join(VOLUME_ID_FILENAME), "VOL-WRONG\n").unwrap();
    assert!(guard_storage(&db, &st_cfg_vid, StoragePolicy::ManagedWrite, "dst").is_err());

    std::fs::write(online_root.join(VOLUME_ID_FILENAME), "VOL-A\n").unwrap();
    assert!(guard_storage(&db, &st_cfg_vid, StoragePolicy::ManagedWrite, "dst").is_ok());

    // 3. DB-recorded volume_id fallback when config volume_id is None
    let st_db_vid = mk_storage("s2", online_root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, None);
    db.upsert_storage(&st_db_vid, "h1", StorageStatus::Online).unwrap();
    db.register_storage_volume_id("s2", "VOL-DB").unwrap();
    // Currently marker is VOL-A != VOL-DB -> must fail closed!
    assert!(guard_storage(&db, &st_db_vid, StoragePolicy::ConflictTarget, "src").is_err());

    std::fs::write(online_root.join(VOLUME_ID_FILENAME), "VOL-DB\n").unwrap();
    assert!(guard_storage(&db, &st_db_vid, StoragePolicy::ConflictTarget, "src").is_ok());
}

#[test]
fn protected_root_detection_handles_nested_and_aliased_paths() {
    let dir = tempfile::tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let nested_bak_root = hot_root.join("nested_backup");
    std::fs::create_dir_all(&nested_bak_root).unwrap();

    let hot = mk_storage("hot", hot_root.clone(), StorageTier::Hot, AccessMode::Managed, BackupMode::None, false, None);
    let bak = mk_storage("bak", nested_bak_root.clone(), StorageTier::Backup, AccessMode::ReadOnly, BackupMode::External, false, None);

    // Non-existent target inside nested protected backup must be rejected regardless of order
    let target_in_bak = nested_bak_root.join("2026").join("IMG_0001.JPG");
    assert!(assert_not_inside_protected_storage(&target_in_bak, &[hot.clone(), bak.clone()]).is_err());
    assert!(assert_not_inside_protected_storage(&target_in_bak, &[bak.clone(), hot.clone()]).is_err());

    // Aliased path using `..` segment into protected backup must also be rejected
    let aliased = hot_root.join("sub").join("..").join("nested_backup").join("IMG_0002.JPG");
    std::fs::create_dir_all(hot_root.join("sub")).unwrap();
    assert!(assert_not_inside_protected_storage(&aliased, &[hot.clone(), bak.clone()]).is_err());

    // Safe target inside hot (outside nested backup) is allowed
    let safe_target = hot_root.join("2026").join("IMG_0003.JPG");
    assert!(assert_not_inside_protected_storage(&safe_target, &[hot, bak]).is_ok());
}
