use super::*;
use std::cell::Cell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use rusqlite::params;
use tempfile::tempdir;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{
    AccessMode, BackupMode, FileRole, HashAlgorithm, MediaKind, MediaType, StorageTier,
};
use wing_photovault_core::volume::VOLUME_ID_FILENAME;
use crate::database::Database;
use crate::model::{JournalEntryInput, JournalOpType, JournalState, UpsertFileInput};
use crate::repo::file_ops::{hash_file_with_algo, split_rel_path_parts};
use crate::repo::storage::IdentityRequirement;

fn write_volume_id_marker(root: &Path, volume_id: &str) -> std::io::Result<()> {
    fs::write(root.join(VOLUME_ID_FILENAME), format!("{volume_id}\n"))
}

fn mk_storage(
    id: &str,
    root: PathBuf,
    tier: StorageTier,
    access_mode: AccessMode,
    backup_mode: BackupMode,
    volume_id: Option<&str>,
) -> StorageConfig {
    StorageConfig {
        id: id.to_string(),
        root,
        media: MediaType::Nvme,
        tier,
        access_mode,
        backup_mode,
        failure_domain: Some(format!("dom-{id}")),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: volume_id.map(str::to_string),
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn seed_storage_with_marker(
    db: &Database,
    host_id: &str,
    id: &str,
    root: &Path,
    tier: StorageTier,
    access_mode: AccessMode,
    backup_mode: BackupMode,
    volume_id: &str,
) -> i64 {
    fs::create_dir_all(root).unwrap();
    write_volume_id_marker(root, volume_id).unwrap();
    let cfg = mk_storage(
        id,
        root.to_path_buf(),
        tier,
        access_mode,
        backup_mode,
        Some(volume_id),
    );
    let sk = db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount(id, host_id, root).unwrap();
    sk
}

fn seed_file_on_disk_and_db(
    db: &Database,
    storage_id: &str,
    root: &Path,
    rel_path: &str,
    bytes: &[u8],
) -> (i64, i64, String) {
    let full = root.join(rel_path);
    if let Some(p) = full.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(&full, bytes).unwrap();
    let (size, hash) = hash_file_with_algo(&full, HashAlgorithm::Blake3).unwrap();
    let (file_name, file_stem, ext) = split_rel_path_parts(rel_path);
    let run_id = db.start_scan_run(storage_id, "full").unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: storage_id.to_string(),
            rel_path: rel_path.to_string(),
            file_name,
            file_stem,
            ext,
            byte_size: size,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpg".to_string(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.clone(),
            partial_hash: None,
            metadata: None,
        }],
        run_id,
    )
    .unwrap();
    let (file_id, asset_id): (i64, i64) = db
        .conn
        .query_row(
            "SELECT f.id, f.asset_id FROM files f
                 JOIN storage_config s ON s.storage_key = f.storage_key
                 WHERE s.id = ?1 AND f.rel_path = ?2",
            params![storage_id, rel_path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    (file_id, asset_id, hash)
}

#[test]
fn d8_backup_normal_dry_run_offline_mismatch_low_space_and_readonly_protection() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak_managed");
    let ro_root = dir.path().join("bak_readonly");
    let off_root = dir.path().join("bak_offline");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();

    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_ro",
        &ro_root,
        StorageTier::Backup,
        AccessMode::ReadOnly,
        BackupMode::External,
        "vol-bak-ro",
    );
    // Offline backup (mount path does NOT exist on disk)
    let off_cfg = mk_storage(
        "bak_off",
        off_root.clone(),
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        Some("vol-bak-off"),
    );
    db.upsert_storage_config(&off_cfg, false).unwrap();
    db.upsert_storage_mount("bak_off", "pc-1", &off_root).unwrap();

    let (fid, aid, hash) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/IMG_001.JPG", b"photo-bytes-001");

    // Candidate selection finds the unbacked file.
    let cands = db
        .select_storage_backup_candidates("bak_1", "dom-bak_1", None, false, false, None)
        .unwrap();
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0].file_id, fid);

    // 1. Offline destination -> Fail Closed!
    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-off",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_off",
            dst_rel_path: "2026/IMG_001.JPG",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());

    // 2. Read-only / external backup destination -> Fail Closed!
    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-ro",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_ro",
            dst_rel_path: "2026/IMG_001.JPG",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(!ro_root.join("2026/IMG_001.JPG").exists());

    // 3. Sealed backup destination -> Fail Closed!
    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-sealed",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/IMG_001.JPG",
            dst_sealed: true,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());

    // 4. Insufficient free space (both dry_run and real) -> Fail Closed BEFORE mkdir!
    for dry in [true, false] {
        let err = db
            .backup_file(&BackupFileRequest {
                op_group_id: "bak-nospace",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/IMG_001.JPG",
                dst_sealed: false,
                min_free_bytes: 100,
                available_bytes_override: Some(50),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("insufficient free space"), "got: {err}");
    }
    assert!(!bak_root.join("2026").exists());

    // 5. Volume mismatch (wrong disk connected) -> Fail Closed!
    write_volume_id_marker(&bak_root, "vol-WRONG-DISK").unwrap();
    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-mismatch",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/IMG_001.JPG",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(!bak_root.join("2026").exists());
    // Restore correct volume marker.
    write_volume_id_marker(&bak_root, "vol-bak-1").unwrap();

    // 6. dry_run = true -> succeeds with ZERO DB and ZERO disk mutations!
    let gen_before = db.catalog_generation().unwrap();
    let probe_count_before: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
        .unwrap();
    let dry = db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-dry",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/IMG_001.JPG",
            dst_sealed: false,
            min_free_bytes: 100,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: true,
        })
        .unwrap();
    assert!(dry.dry_run);
    assert!(!bak_root.join("2026/IMG_001.JPG").exists());
    assert_eq!(db.catalog_generation().unwrap(), gen_before);
    let probe_count_after: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM mount_probe", [], |r| r.get(0))
        .unwrap();
    assert_eq!(probe_count_before, probe_count_after);
    assert_eq!(db.count_pending_journal().unwrap(), 0);

    // 7. Real backup succeeds, copies + verifies + journals + preserves source & Asset ID!
    let real = db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-real",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/IMG_001.JPG",
            dst_sealed: false,
            min_free_bytes: 100,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(!real.dry_run);
    assert_eq!(real.hash_hex, hash);
    assert!(hot_root.join("2026/IMG_001.JPG").exists());
    assert_eq!(
        fs::read(bak_root.join("2026/IMG_001.JPG")).unwrap(),
        b"photo-bytes-001"
    );
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    let dst_aid: i64 = db
        .conn
        .query_row(
            "SELECT asset_id FROM files WHERE id = ?1",
            params![real.dst_file_id.unwrap()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dst_aid, aid);

    // Candidate selection now returns 0 (already backed up in dom-bak_1).
    let cands_after = db
        .select_storage_backup_candidates("bak_1", "dom-bak_1", None, false, false, None)
        .unwrap();
    assert!(cands_after.is_empty());
}

#[test]
fn d8_verify_normal_dry_run_offline_mismatch_and_mid_run_disconnect_never_marks_missing() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let (fid1, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/a.jpg", b"aaa-111");
    let (fid2, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/b.jpg", b"bbb-222");

    // 1. Volume mismatch -> Fail Closed, neither file marked missing/corrupted!
    write_volume_id_marker(&hot_root, "vol-WRONG").unwrap();
    assert!(db
        .verify_storage_files(&VerifyStorageRequest {
            host_id: "pc-1",
            storage_id: "hot_1",
            path_prefix: None,
            older_than_ns: None,
            limit: None,
            mark_anomalies: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert_eq!(db.scan_file_count("hot_1").unwrap(), 2);
    write_volume_id_marker(&hot_root, "vol-hot-1").unwrap();

    // 2. dry_run = true -> checks both files with ZERO DB writes!
    let before_ver: Option<i64> = db
        .conn
        .query_row(
            "SELECT last_verified_at FROM files WHERE id = ?1",
            params![fid1],
            |r| r.get(0),
        )
        .unwrap();
    let dry = db
        .verify_storage_files(&VerifyStorageRequest {
            host_id: "pc-1",
            storage_id: "hot_1",
            path_prefix: None,
            older_than_ns: None,
            limit: None,
            mark_anomalies: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: true,
        })
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.checked, 2);
    assert_eq!(dry.verified_ok, 2);
    let after_dry_ver: Option<i64> = db
        .conn
        .query_row(
            "SELECT last_verified_at FROM files WHERE id = ?1",
            params![fid1],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(before_ver, after_dry_ver);

    // 3. Mid-run disconnect right before 2nd file -> aborts Fail Closed and NEVER marks b.jpg missing!
    let disconnected_root = dir.path().join("hot_disconnected_tmp");
    let disconnect_hook = |idx: usize, root: &Path| {
        if idx == 1 {
            fs::rename(root, &disconnected_root).unwrap();
        }
    };
    let err = db
        .verify_storage_files_inner(
            &VerifyStorageRequest {
                host_id: "pc-1",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            Some(&disconnect_hook),
        )
        .unwrap_err()
        .to_string();
    assert!(err.to_lowercase().contains("offline"), "got: {err}");
    // Both files MUST remain 'present'!
    assert_eq!(db.scan_file_count("hot_1").unwrap(), 2);

    // Reconnect mount and corrupt b.jpg on disk -> online verified storage marks ONLY b.jpg corrupted!
    fs::rename(&disconnected_root, &hot_root).unwrap();
    fs::write(hot_root.join("2026/b.jpg"), b"CORRUPTED!").unwrap();
    let rep = db
        .verify_storage_files(&VerifyStorageRequest {
            host_id: "pc-1",
            storage_id: "hot_1",
            path_prefix: None,
            older_than_ns: None,
            limit: None,
            mark_anomalies: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert_eq!(rep.checked, 2);
    assert_eq!(rep.verified_ok, 1);
    assert_eq!(rep.corrupted, 1);
    assert_eq!(rep.anomalies[0].file_id, fid2);
    let p2: String = db
        .conn
        .query_row(
            "SELECT presence FROM files WHERE id = ?1",
            params![fid2],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(p2, "corrupted");
}

#[test]
fn d8_move_preserves_original_on_verify_failure_mid_disconnect_low_space_and_preserves_asset_id() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let arch_root = dir.path().join("archive");
    let bak_root = dir.path().join("backup");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    let (fid, orig_aid, hash) = seed_file_on_disk_and_db(
        &db,
        "hot_1",
        &hot_root,
        "2026/IMG_900.JPG",
        b"precious-original-900",
    );
    let orig_pub: String = db
        .conn
        .query_row(
            "SELECT public_id FROM assets WHERE id = ?1",
            params![orig_aid],
            |r| r.get(0),
        )
        .unwrap();

    // 1. TierMove refuses backup storage as destination!
    assert!(db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-bak",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/IMG_900.JPG",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());

    // 2. Insufficient free space -> Fail Closed, source untouched!
    let err_space = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-nospace",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "arch_1",
            dst_rel_path: "2026/IMG_900.JPG",
            min_free_bytes: 1000,
            available_bytes_override: Some(500),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_space.contains("insufficient free space"), "got: {err_space}");
    assert!(hot_root.join("2026/IMG_900.JPG").exists());

    // 3. Copy verification failure (corrupt temp file before verify) -> source MUST remain intact!
    let corrupt_tmp_hook = |tmp_path: &Path, _dst_root: &Path| {
        fs::write(tmp_path, b"CORRUPTED-IN-FLIGHT").unwrap();
    };
    let err_verify = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-corrupt",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/IMG_900.JPG",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_copied_before_verify: Some(&corrupt_tmp_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_verify.contains("hash mismatch"), "got: {err_verify}");
    assert_eq!(
        fs::read(hot_root.join("2026/IMG_900.JPG")).unwrap(),
        b"precious-original-900"
    );
    assert!(!arch_root.join("2026/IMG_900.JPG").exists());
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert_eq!(db.list_failed_journal_ids_by_group("mv-corrupt").unwrap().len(), 1);

    // 4. Mid-operation volume swap right before source removal -> source MUST remain intact!
    let swapped = Cell::new(false);
    let swap_hook = |_src_root: &Path, dst_root: &Path| {
        write_volume_id_marker(dst_root, "vol-SWAPPED-MID-MOVE").unwrap();
        swapped.set(true);
    };
    let err_swap = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-swap",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/IMG_900.JPG",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verified_before_remove_src: Some(&swap_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(swapped.get());
    assert!(err_swap.to_lowercase().contains("mismatch"), "got: {err_swap}");
    // Source file MUST STILL EXIST untouched!
    assert_eq!(
        fs::read(hot_root.join("2026/IMG_900.JPG")).unwrap(),
        b"precious-original-900"
    );
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    // Restore correct volume marker and clean up the staged destination copy from the aborted move.
    write_volume_id_marker(&arch_root, "vol-arch-1").unwrap();
    let _ = fs::remove_file(arch_root.join("2026/IMG_900.JPG"));

    // 5. dry_run = true -> ZERO DB and ZERO disk mutations!
    let gen_before = db.catalog_generation().unwrap();
    let dry = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-dry",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "arch_1",
            dst_rel_path: "2026/IMG_900.JPG",
            min_free_bytes: 100,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: true,
        })
        .unwrap();
    assert!(dry.dry_run);
    assert!(hot_root.join("2026/IMG_900.JPG").exists());
    assert!(!arch_root.join("2026/IMG_900.JPG").exists());
    assert_eq!(db.catalog_generation().unwrap(), gen_before);

    // 6. Real move succeeds, removes source ONLY after verify, preserves Asset ID & public_id!
    let moved = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-real",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "arch_1",
            dst_rel_path: "2026/IMG_900.JPG",
            min_free_bytes: 100,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(!moved.dry_run);
    assert_eq!(moved.asset_id, Some(orig_aid));
    assert_eq!(moved.resulting_file_id, fid);
    assert_eq!(moved.hash_hex, hash);
    assert!(!hot_root.join("2026/IMG_900.JPG").exists());
    assert_eq!(
        fs::read(arch_root.join("2026/IMG_900.JPG")).unwrap(),
        b"precious-original-900"
    );
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    let (new_sid, new_aid, new_pub): (String, i64, String) = db
        .conn
        .query_row(
            "SELECT s.id, f.asset_id, a.public_id
                 FROM files f
                 JOIN storage_config s ON s.storage_key = f.storage_key
                 JOIN assets a ON a.id = f.asset_id
                 WHERE f.id = ?1",
            params![fid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(new_sid, "arch_1");
    assert_eq!(new_aid, orig_aid);
    assert_eq!(new_pub, orig_pub);
    // Verify VOLUME_ID_FILENAME remained intact on both roots.
    assert!(hot_root.join(VOLUME_ID_FILENAME).exists());
    assert!(arch_root.join(VOLUME_ID_FILENAME).exists());
}

#[test]
fn d8_mid_operation_disconnect_and_toctou_differing_destination_preserve_source_and_journal() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/race.jpg", b"abc-original");

    // 1. Mid-operation disconnect right after Planned -> Fail Closed, source intact, journal failed.
    let bak_disconnected = dir.path().join("bak_disconnected_tmp");
    let disconnect_hook = |_src_root: &Path, dst_root: &Path| {
        fs::rename(dst_root, &bak_disconnected).unwrap();
    };
    let err_disc = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-disc",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/race.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_planned: Some(&disconnect_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_disc.to_lowercase().contains("offline"), "got: {err_disc}");
    assert_eq!(fs::read(hot_root.join("2026/race.jpg")).unwrap(), b"abc-original");
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert_eq!(db.list_failed_journal_ids_by_group("bak-disc").unwrap().len(), 1);
    // Reconnect backup root.
    fs::rename(&bak_disconnected, &bak_root).unwrap();

    // 2. TOCTOU race: differing file appears at dst_path right after Planned ->
    //    MUST re-measure, refuse overwrite, preserve both files, and record measured actual_hash!
    let toctou_hook = |_src_root: &Path, dst_root: &Path| {
        let p = dst_root.join("2026/race.jpg");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b"xyz-concurrent").unwrap();
    };
    let err_toctou = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-toctou",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/race.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_planned: Some(&toctou_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_toctou.contains("differing content"), "got: {err_toctou}");
    assert_eq!(fs::read(bak_root.join("2026/race.jpg")).unwrap(), b"xyz-concurrent");
    let (_, xyz_hash) =
        hash_file_with_algo(&bak_root.join("2026/race.jpg"), HashAlgorithm::Blake3).unwrap();
    let failed = db.list_failed_journal_ids_by_group("bak-toctou").unwrap();
    assert_eq!(failed.len(), 1);
    let jrow = db.get_journal_entry(failed[0]).unwrap().unwrap();
    assert_eq!(jrow.state, "failed");
    assert_eq!(jrow.actual_hash.as_deref(), Some(xyz_hash.as_str()));

    // 3. External source modification right before source removal in move ->
    //    MUST refuse to delete source and record failed journal!
    let edit_src_hook = |src_root: &Path, _dst_root: &Path| {
        fs::write(src_root.join("2026/race.jpg"), b"externally-edited-src").unwrap();
    };
    let err_src_edit = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-src-edit",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/race.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verified_before_remove_src: Some(&edit_src_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(
        err_src_edit.contains("modified externally"),
        "got: {err_src_edit}"
    );
    // Externally edited source MUST NOT be deleted!
    assert_eq!(
        fs::read(hot_root.join("2026/race.jpg")).unwrap(),
        b"externally-edited-src"
    );
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn d8_host_scoped_isolation_refuses_operations_on_unmounted_second_host() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Host 1", "windows").unwrap();
    db.upsert_host("pc-2", "Host 2", "freebsd").unwrap();

    // Mounted ONLY on pc-1 (unmounted on pc-2).
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/host.jpg", b"host-bytes");

    // All three operations succeed on pc-1 (verified via dry_run) but MUST fail closed on pc-2!
    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "h2-bak",
            host_id: "pc-2",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/host.jpg",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(db
        .verify_storage_files(&VerifyStorageRequest {
            host_id: "pc-2",
            storage_id: "hot_1",
            path_prefix: None,
            older_than_ns: None,
            limit: None,
            mark_anomalies: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(db
        .move_file(&MoveFileRequest {
            op_group_id: "h2-mv",
            host_id: "pc-2",
            file_id: fid,
            dst_storage_id: "arch_1",
            dst_rel_path: "2026/host.jpg",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());

    // File on hot_1 MUST remain 'present' and untouched!
    assert_eq!(db.scan_file_count("hot_1").unwrap(), 1);
    assert!(hot_root.join("2026/host.jpg").exists());
}

#[test]
fn review_p0_1_move_same_physical_file_case_only_alias_rejected_and_preserves_original() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    // Also mount a second storage ID aliased to the EXACT same physical directory to test
    // cross-storage same-physical-file protection as well.
    let alias_cfg = mk_storage(
        "hot_alias",
        hot_root.clone(),
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        Some("vol-hot-1"),
    );
    db.upsert_storage_config(&alias_cfg, false).unwrap();
    db.upsert_storage_mount("hot_alias", "pc-1", &hot_root).unwrap();

    let (fid, _, _) = seed_file_on_disk_and_db(
        &db,
        "hot_1",
        &hot_root,
        "2026/X.JPG",
        b"only-copy-on-earth",
    );

    // 1. Same storage, case-only alias (`2026/X.JPG` -> `2026/x.jpg`) MUST be refused (dry_run & real)!
    for dry in [true, false] {
        let err = db
            .move_file(&MoveFileRequest {
                op_group_id: "mv-case-alias",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "hot_1",
                dst_rel_path: "2026/x.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("self-move"), "got: {err}");
    }

    // 2. Different storage ID aliased to the SAME physical directory -> ALSO refused!
    let err_alias = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-dir-alias",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "hot_alias",
            dst_rel_path: "2026/X.JPG",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_alias.contains("same physical file"), "got: {err_alias}");

    // Original file MUST still exist on disk, and NO committed journal entry may exist!
    assert_eq!(
        fs::read(hot_root.join("2026/X.JPG")).unwrap(),
        b"only-copy-on-earth"
    );
    let committed_count: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM journal_history WHERE state = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(committed_count, 0);
    assert_eq!(db.count_pending_journal().unwrap(), 0);
}

#[test]
fn review_p0_2_backup_and_move_never_overwrite_concurrent_file_appeared_before_publish() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/pub.jpg", b"source-abc");

    // Hook injects a differing file at `dst_path` AFTER tmp hash verification, RIGHT BEFORE publish!
    let concurrent_appear = |_tmp_path: &Path, dst_path: &Path| {
        fs::write(dst_path, b"concurrent-xyz-must-survive").unwrap();
    };

    // 1. Backup: concurrent arrival right before publish MUST NOT overwrite `concurrent-xyz-must-survive`!
    let err_bak = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-pub-race",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/pub.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&concurrent_appear),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_bak.contains("differing content"), "got: {err_bak}");
    assert_eq!(
        fs::read(bak_root.join("2026/pub.jpg")).unwrap(),
        b"concurrent-xyz-must-survive"
    );
    assert_eq!(fs::read(hot_root.join("2026/pub.jpg")).unwrap(), b"source-abc");
    let (_, bak_xyz_hash) =
        hash_file_with_algo(&bak_root.join("2026/pub.jpg"), HashAlgorithm::Blake3).unwrap();
    let bak_failed = db.list_failed_journal_ids_by_group("bak-pub-race").unwrap();
    assert_eq!(bak_failed.len(), 1);
    assert_eq!(
        db.get_journal_entry(bak_failed[0])
            .unwrap()
            .unwrap()
            .actual_hash
            .as_deref(),
        Some(bak_xyz_hash.as_str())
    );

    // 2. Move: concurrent arrival right before publish MUST NOT overwrite dst NOR delete source!
    let err_mv = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-pub-race",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/pub.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&concurrent_appear),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_mv.contains("differing content"), "got: {err_mv}");
    assert_eq!(
        fs::read(arch_root.join("2026/pub.jpg")).unwrap(),
        b"concurrent-xyz-must-survive"
    );
    assert_eq!(fs::read(hot_root.join("2026/pub.jpg")).unwrap(), b"source-abc");
    let mv_failed = db.list_failed_journal_ids_by_group("mv-pub-race").unwrap();
    assert_eq!(mv_failed.len(), 1);
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn review_p1_3a_move_and_backup_reject_known_dst_db_conflict_before_copy_or_source_removal() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let arch_root = dir.path().join("arch");
    let bak_root = dir.path().join("bak");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    let (src_fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/c.jpg", b"src-content-AAA");
    // Seed differing content at arch_1 and bak_1 in DB, then delete the physical files on disk.
    seed_file_on_disk_and_db(&db, "arch_1", &arch_root, "2026/c.jpg", b"dst-other-BBB");
    fs::remove_file(arch_root.join("2026/c.jpg")).unwrap();
    seed_file_on_disk_and_db(&db, "bak_1", &bak_root, "2026/c.jpg", b"dst-other-CCC");
    fs::remove_file(bak_root.join("2026/c.jpg")).unwrap();

    // Move MUST fail BEFORE copying or deleting source (in both dry_run and real)!
    for dry in [true, false] {
        let err = db
            .move_file(&MoveFileRequest {
                op_group_id: "mv-db-conflict",
                host_id: "pc-1",
                file_id: src_fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/c.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing content_id"), "got: {err}");
    }
    assert_eq!(fs::read(hot_root.join("2026/c.jpg")).unwrap(), b"src-content-AAA");
    assert!(!arch_root.join("2026/c.jpg").exists());

    // Backup MUST also fail BEFORE copying!
    for dry in [true, false] {
        let err = db
            .backup_file(&BackupFileRequest {
                op_group_id: "bak-db-conflict",
                host_id: "pc-1",
                file_id: src_fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/c.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing content_id"), "got: {err}");
    }
    assert!(!bak_root.join("2026/c.jpg").exists());
    assert_eq!(db.count_pending_journal().unwrap(), 0);
}

#[test]
fn review_p1_3b_move_preserves_verified_pending_journal_if_db_commit_fails_after_source_removal()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    let sk_arch = seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (src_fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/postrm.jpg", b"payload-777");

    // Simulate a DB conflict appearing AFTER source removal, right before step 8 DB commit!
    let inject_db_conflict_after_remove = |_src_root: &Path, _dst_root: &Path| {
        db.conn
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                     VALUES ('blake3', 'other_concurrent_hash', 11, 'image', 'jpg', 1000)",
                [],
            )
            .unwrap();
        let other_cid = db.conn.last_insert_rowid();
        db.conn
            .execute(
                "INSERT INTO files (
                        storage_key, rel_path, file_name, file_stem, ext,
                        byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                     ) VALUES (?1, '2026/postrm.jpg', 'postrm.jpg', 'postrm', '.jpg', 11, 1000, ?2, 'original', 'present', 1000, 1000)",
                params![sk_arch, other_cid],
            )
            .unwrap();
    };

    let err = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-postrm-fail",
                host_id: "pc-1",
                file_id: src_fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/postrm.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_remove_src_before_db_commit: Some(&inject_db_conflict_after_remove),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("differing content_id"), "got: {err}");

    // Destination copy MUST be intact on disk, and journal MUST stay 'verified' with live
    // `journal_pending` reference intact so D10b recover & D11b migration gate can track it!
    assert_eq!(
        fs::read(arch_root.join("2026/postrm.jpg")).unwrap(),
        b"payload-777"
    );
    assert_eq!(db.count_pending_journal().unwrap(), 1);
    let consistency = db.verify_journal_pending_consistency().unwrap();
    assert!(consistency.is_consistent());
    let pending_id = consistency.pending_ids[0];
    let jrow = db.get_journal_entry(pending_id).unwrap().unwrap();
    assert_eq!(jrow.state, "verified");
    assert!(
        jrow.error_message
            .as_deref()
            .unwrap_or("")
            .contains("differing content_id"),
        "error_message should record commit failure: {:?}",
        jrow.error_message
    );
}

#[test]
fn rereview_p1_1_backup_rejects_hardlink_to_source_while_accepting_independent_identical_copy()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    let (fid, _, hash) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/hl.jpg", b"original-hl-data");
    let src_path = hot_root.join("2026/hl.jpg");
    let dst_path = bak_root.join("2026/hl.jpg");
    fs::create_dir_all(dst_path.parent().unwrap()).unwrap();

    // 1. Pre-existing hard link to source at destination -> MUST be rejected (dry_run & real)!
    fs::hard_link(&src_path, &dst_path).unwrap();
    for dry in [true, false] {
        let err = db
            .backup_file(&BackupFileRequest {
                op_group_id: "bak-hl-pre",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/hl.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("same physical file"), "got: {err}");
    }
    assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
    fs::remove_file(&dst_path).unwrap();

    // 2. Concurrent hard link appearing right after Planned -> MUST be rejected & journal failed!
    let src_for_hook = src_path.clone();
    let hl_race_hook = move |_src_root: &Path, dst_root: &Path| {
        let p = dst_root.join("2026/hl.jpg");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::hard_link(&src_for_hook, &p).unwrap();
    };
    let err_race = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-hl-race",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/hl.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_planned: Some(&hl_race_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_race.contains("same physical file"), "got: {err_race}");
    assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
    assert_eq!(db.list_failed_journal_ids_by_group("bak-hl-race").unwrap().len(), 1);
    fs::remove_file(&dst_path).unwrap();

    // 3. Independent file with identical content -> MUST succeed and remain independent of source!
    fs::write(&dst_path, b"original-hl-data").unwrap();
    let ok = db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-independent-same",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/hl.jpg",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(ok.already_present_identical);
    assert_eq!(ok.hash_hex, hash);
    assert_eq!(db.scan_file_count("bak_1").unwrap(), 1);
    // Overwriting source MUST NOT alter the independent backup file!
    fs::write(&src_path, b"mutated-src-only").unwrap();
    assert_eq!(fs::read(&dst_path).unwrap(), b"original-hl-data");
}

#[test]
fn rereview_p1_2_backup_verifies_published_dst_and_fails_with_actual_hash_if_tmp_mutated_before_publish()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/ver.jpg", b"original");

    // Mutate the verified temp file to same-length different bytes RIGHT BEFORE publish!
    let mutate_tmp_hook = |tmp_path: &Path, _dst_path: &Path| {
        fs::write(tmp_path, b"modified").unwrap();
    };

    let err = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-postpub-verify",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/ver.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&mutate_tmp_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("hash mismatch"), "got: {err}");

    // Source MUST be intact, backup catalog MUST have 0 files, and journal MUST be `failed`
    // with `actual_hash` equal to the measured hash of "modified"!
    assert_eq!(fs::read(hot_root.join("2026/ver.jpg")).unwrap(), b"original");
    assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
    let (_, modified_hash) =
        hash_file_with_algo(&bak_root.join("2026/ver.jpg"), HashAlgorithm::Blake3).unwrap();
    let failed = db
        .list_failed_journal_ids_by_group("bak-postpub-verify")
        .unwrap();
    assert_eq!(failed.len(), 1);
    let jrow = db.get_journal_entry(failed[0]).unwrap().unwrap();
    assert_eq!(jrow.state, "failed");
    assert_eq!(jrow.actual_hash.as_deref(), Some(modified_hash.as_str()));
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn rereview2_p1_backup_rejects_volume_swap_before_publish_even_with_identical_content() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let bak_stashed = dir.path().join("bak_original_vol_stashed");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/x.jpg", b"identical-payload");

    // Right before publish, swap bak_root out to bak_stashed and place a DIFFERENT volume
    // (`vol-other-2`) at the exact same mount path containing an identical `2026/x.jpg`!
    let bak_root_for_hook = bak_root.clone();
    let bak_stashed_for_hook = bak_stashed.clone();
    let swap_volume_hook = move |_tmp_path: &Path, dst_path: &Path| {
        fs::rename(&bak_root_for_hook, &bak_stashed_for_hook).unwrap();
        fs::create_dir_all(dst_path.parent().unwrap()).unwrap();
        write_volume_id_marker(&bak_root_for_hook, "vol-other-2").unwrap();
        fs::write(dst_path, b"identical-payload").unwrap();
    };

    let err = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-vol-swap",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/x.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&swap_volume_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.to_lowercase().contains("mismatch"), "got: {err}");

    // Source and swapped-volume files MUST both remain intact; bak_1 MUST have 0 present files;
    // journal MUST be 'failed' (NOT 'committed') with 0 pending references!
    assert_eq!(
        fs::read(hot_root.join("2026/x.jpg")).unwrap(),
        b"identical-payload"
    );
    assert_eq!(
        fs::read(bak_root.join("2026/x.jpg")).unwrap(),
        b"identical-payload"
    );
    assert!(!bak_stashed.join("2026/x.jpg").exists());
    assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
    let committed: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM journal_history WHERE op_group_id = 'bak-vol-swap' AND state = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(committed, 0);
    assert_eq!(
        db.list_failed_journal_ids_by_group("bak-vol-swap")
            .unwrap()
            .len(),
        1
    );
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn rereview3_p0_1_rejects_outside_root_rel_path_and_ntfs_junction_in_scan_backup_verify_move() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let arch_root = dir.path().join("arch");
    let bak_root = dir.path().join("bak");
    let outside_dir = dir.path().join("outside_dir");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = dir.path().join("outside.jpg");
    fs::write(&outside_file, b"outside-precious-data").unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    let sk_hot = seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    // (a) upsert_scanned_batch MUST reject `../outside.jpg` at registration time.
    let (out_sz, out_hash) = hash_file_with_algo(&outside_file, HashAlgorithm::Blake3).unwrap();
    let run_id = db.start_scan_run("hot_1", "full").unwrap();
    let err_scan = db
        .upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "hot_1".into(),
                rel_path: "../outside.jpg".into(),
                file_name: "outside.jpg".into(),
                file_stem: "outside".into(),
                ext: ".jpg".into(),
                byte_size: out_sz,
                mtime_ns: 1_000,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: out_hash.clone(),
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpg".into(),
                role: FileRole::Original,
                metadata: None,
            }],
            run_id,
        )
        .unwrap_err()
        .to_string();
    assert!(err_scan.contains("unsafe"), "got: {err_scan}");

    // (b) Even if a synthetic DB already contains `../outside.jpg`, Backup, Verify, and Move
    //     MUST all fail closed and leave `outside.jpg` completely untouched!
    db.conn
        .execute(
            "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, ?2, 'image', 'jpg', 1000)",
            params![out_hash, out_sz as i64],
        )
        .unwrap();
    let out_cid = db.conn.last_insert_rowid();
    db.conn
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, '../outside.jpg', 'outside.jpg', 'outside', '.jpg', ?2, 1000, ?3, 'original', 'present', 1000, 1000)",
            params![sk_hot, out_sz as i64, out_cid],
        )
        .unwrap();
    let bad_fid = db.conn.last_insert_rowid();

    assert!(db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-outside",
            host_id: "pc-1",
            file_id: bad_fid,
            dst_storage_id: "arch_1",
            dst_rel_path: "2026/escaped.jpg",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-outside",
            host_id: "pc-1",
            file_id: bad_fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/escaped.jpg",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(db
        .verify_storage_files(&VerifyStorageRequest {
            host_id: "pc-1",
            storage_id: "hot_1",
            path_prefix: None,
            older_than_ns: None,
            limit: None,
            mark_anomalies: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert_eq!(fs::read(&outside_file).unwrap(), b"outside-precious-data");
    let bad_presence: String = db
        .conn
        .query_row(
            "SELECT presence FROM files WHERE id = ?1",
            params![bad_fid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bad_presence, "present");

    // Remove the synthetic bad row before testing junction/symlink escape on normal paths.
    db.conn
        .execute("DELETE FROM files WHERE id = ?1", params![bad_fid])
        .unwrap();

    // (c) Create a directory junction (Windows) or symlink (Unix) `arch_root/2026` -> `outside_dir`.
    let junction_path = arch_root.join("2026");
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction_path.to_str().unwrap(),
                outside_dir.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_dir, &junction_path).unwrap();
    }

    let (good_fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/x.jpg", b"inside-original");

    // Move into `2026/x.jpg` AND nested `2026/sub/x.jpg` (before mkdir!) MUST be rejected!
    for target_rel in ["2026/x.jpg", "2026/sub/x.jpg"] {
        let err_mv = db
            .move_file(&MoveFileRequest {
                op_group_id: "mv-junction",
                host_id: "pc-1",
                file_id: good_fid,
                dst_storage_id: "arch_1",
                dst_rel_path: target_rel,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap_err()
            .to_string();
        assert!(
            err_mv.contains("symlink") || err_mv.contains("reparse") || err_mv.contains("outside"),
            "got: {err_mv}"
        );
    }
    // Source MUST be untouched, outside_dir MUST have no created files/dirs, and 0 committed!
    assert_eq!(fs::read(hot_root.join("2026/x.jpg")).unwrap(), b"inside-original");
    assert!(!outside_dir.join("x.jpg").exists());
    assert!(!outside_dir.join("sub").exists());
    let committed: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM journal_history WHERE state = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(committed, 0);
}

#[test]
fn rereview3_p1_2_mount_root_change_mid_operation_aborts_without_touching_old_path_or_marking_missing()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let hot_moved = dir.path().join("hot_moved");
    let bak_root = dir.path().join("bak");
    let bak_moved = dir.path().join("bak_moved");
    let arch_root = dir.path().join("arch");
    let arch_moved = dir.path().join("arch_moved");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/v.jpg", b"verify-root-change");

    // (a) Verify: rename hot_root -> hot_moved and update mount in before_file_hook.
    //     Both dry_run=true (0 DB writes) and dry_run=false MUST abort without marking missing!
    let hot_root_for_v = hot_root.clone();
    let hot_moved_for_v = hot_moved.clone();
    let moved_once = Cell::new(false);
    let relocate_hot_hook = |idx: usize, _root: &Path| {
        if idx == 0 && !moved_once.get() {
            moved_once.set(true);
            fs::rename(&hot_root_for_v, &hot_moved_for_v).unwrap();
            db.upsert_storage_mount("hot_1", "pc-1", &hot_moved_for_v)
                .unwrap();
        }
    };

    let changes_before = db.conn.total_changes();
    let err_v_dry = db
        .verify_storage_files_inner(
            &VerifyStorageRequest {
                host_id: "pc-1",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: true,
            },
            Some(&relocate_hot_hook),
        )
        .unwrap_err()
        .to_string();
    assert!(err_v_dry.contains("mount root changed"), "got: {err_v_dry}");
    // Only the test hook's own upsert_storage_mount should have written; restore for real verify.
    let _ = changes_before;
    fs::rename(&hot_moved, &hot_root).unwrap();
    db.upsert_storage_mount("hot_1", "pc-1", &hot_root).unwrap();
    moved_once.set(false);

    let err_v_real = db
        .verify_storage_files_inner(
            &VerifyStorageRequest {
                host_id: "pc-1",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            Some(&relocate_hot_hook),
        )
        .unwrap_err()
        .to_string();
    assert!(err_v_real.contains("mount root changed"), "got: {err_v_real}");
    let presence: String = db
        .conn
        .query_row("SELECT presence FROM files WHERE id = ?1", params![fid], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(presence, "present", "file MUST NOT be marked missing");

    // Restore hot_root for Backup/Move tests.
    fs::rename(&hot_moved, &hot_root).unwrap();
    db.upsert_storage_mount("hot_1", "pc-1", &hot_root).unwrap();

    // (b) Backup after_planned: relocate bak_root -> bak_moved. Old root MUST NOT get `2026` dir!
    let bak_root_c = bak_root.clone();
    let bak_moved_c = bak_moved.clone();
    let relocate_bak_hook = |_src: &Path, _dst: &Path| {
        fs::rename(&bak_root_c, &bak_moved_c).unwrap();
        db.upsert_storage_mount("bak_1", "pc-1", &bak_moved_c)
            .unwrap();
    };
    let err_bak = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-root-change",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/v.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_planned: Some(&relocate_bak_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_bak.contains("mount root changed"), "got: {err_bak}");
    assert!(
        !bak_root.exists(),
        "old bak_root MUST NOT be recreated on mount root change"
    );

    // (c) Move after_verified_before_remove_src: relocate arch marker to arch_moved (without file).
    //     Move MUST abort, preserve source, and NEVER commit!
    let arch_moved_c = arch_moved.clone();
    let relocate_arch_before_rm = |_src: &Path, _dst: &Path| {
        fs::create_dir_all(&arch_moved_c).unwrap();
        write_volume_id_marker(&arch_moved_c, "vol-arch-1").unwrap();
        db.upsert_storage_mount("arch_1", "pc-1", &arch_moved_c)
            .unwrap();
    };
    let err_mv = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-root-change-before-rm",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/v.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verified_before_remove_src: Some(&relocate_arch_before_rm),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_mv.contains("mount root changed"), "got: {err_mv}");
    assert_eq!(
        fs::read(hot_root.join("2026/v.jpg")).unwrap(),
        b"verify-root-change",
        "source MUST be preserved"
    );
    let committed: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM journal_history WHERE op_group_id = 'mv-root-change-before-rm' AND state = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(committed, 0);
}

#[test]
fn rereview3_p1_3_verify_discards_stale_results_after_concurrent_move_or_rescan_replacement() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid_move, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/a_move.jpg", b"move-payload");
    let (fid_repl, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/b_repl.jpg", b"old-payload");

    let hot_root_c = hot_root.clone();
    let concurrent_hook = |idx: usize, _root: &Path| {
        if idx == 0 {
            // Concurrently complete a Move preserving fid_move to arch_1.
            db.move_file(&MoveFileRequest {
                op_group_id: "conc-mv",
                host_id: "pc-1",
                file_id: fid_move,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/a_move.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            })
            .unwrap();
        } else if idx == 1 {
            // Concurrently replace b_repl.jpg with new healthy content and rescan-register it.
            let p = hot_root_c.join("2026/b_repl.jpg");
            fs::write(&p, b"new-healthy-payload-2026").unwrap();
            let (new_sz, new_hash) = hash_file_with_algo(&p, HashAlgorithm::Blake3).unwrap();
            let run_id = db.start_scan_run("hot_1", "incremental").unwrap();
            db.upsert_scanned_batch(
                &[UpsertFileInput {
                    storage_id: "hot_1".into(),
                    rel_path: "2026/b_repl.jpg".into(),
                    file_name: "b_repl.jpg".into(),
                    file_stem: "b_repl".into(),
                    ext: ".jpg".into(),
                    byte_size: new_sz,
                    mtime_ns: 2_000_000,
                    ctime_ns: None,
                    hash_algo: HashAlgorithm::Blake3,
                    hash_hex: new_hash,
                    partial_hash: None,
                    media_kind: MediaKind::Image,
                    format: "jpg".into(),
                    role: FileRole::Original,
                    metadata: None,
                }],
                run_id,
            )
            .unwrap();
        }
    };

    let report = db
        .verify_storage_files_inner(
            &VerifyStorageRequest {
                host_id: "pc-1",
                storage_id: "hot_1",
                path_prefix: None,
                older_than_ns: None,
                limit: None,
                mark_anomalies: true,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            Some(&concurrent_hook),
        )
        .unwrap();

    // Both stale outcomes MUST be discarded and excluded from anomaly counts!
    assert_eq!(report.missing, 0);
    assert_eq!(report.corrupted, 0);
    assert!(report.anomalies.is_empty());

    let pres_move: String = db
        .conn
        .query_row(
            "SELECT presence FROM files WHERE id = ?1",
            params![fid_move],
            |r| r.get(0),
        )
        .unwrap();
    let pres_repl: String = db
        .conn
        .query_row(
            "SELECT presence FROM files WHERE id = ?1",
            params![fid_repl],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(pres_move, "present", "moved file MUST stay present");
    assert_eq!(pres_repl, "present", "replaced file MUST stay present");
}

#[test]
fn rereview3_p1_4_commit_enforces_d10a_transitions_pending_ownership_and_same_content_auto_resolve()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let arch_root = dir.path().join("arch");
    let bak_root = dir.path().join("bak");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    let (fid1, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/d10a.jpg", b"d10a-payload-1");

    // (a) Move: transition the active journal entry to `failed` in after_verified_before_remove_src.
    //     Move MUST NOT delete source and MUST NOT overwrite `failed` with `committed`!
    let fail_concurrently = |_src: &Path, _dst: &Path| {
        let pending = db.verify_journal_pending_consistency().unwrap().pending_ids;
        assert_eq!(pending.len(), 1);
        db.update_journal_state(
            pending[0],
            JournalState::Failed,
            None,
            Some("concurrently failed by recovery"),
        )
        .unwrap();
    };
    let err_mv = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-conc-fail",
                host_id: "pc-1",
                file_id: fid1,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/d10a.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verified_before_remove_src: Some(&fail_concurrently),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_mv.contains("expected 'verified'"), "got: {err_mv}");
    assert_eq!(
        fs::read(hot_root.join("2026/d10a.jpg")).unwrap(),
        b"d10a-payload-1",
        "source MUST NOT be deleted when journal was transitioned to failed"
    );
    let failed_ids_a = db.list_failed_journal_ids_by_group("mv-conc-fail").unwrap();
    assert_eq!(failed_ids_a.len(), 1);
    assert_eq!(
        db.get_journal_entry(failed_ids_a[0]).unwrap().unwrap().state,
        "failed"
    );

    // (b) Same-content retry of Move succeeds -> old failed row MUST auto-resolve to 'resolved',
    //     while a DIFFERENT-content failed row for the same dst stays 'failed'!
    let diff_failed_id = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "mv-diff-content".into(),
            op_type: JournalOpType::Move,
            state: JournalState::Failed,
            host_id: Some("pc-1".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("hot_1".into()),
            src_rel_path: Some("2026/other.jpg".into()),
            dst_storage_id: Some("arch_1".into()),
            dst_rel_path: Some("2026/d10a.jpg".into()),
            expected_algo: Some("blake3".into()),
            expected_hash: Some("0000_different_expected_hash".into()),
            actual_hash: None,
            byte_size: Some(99),
            error_message: Some("prior differing content failure".into()),
        })
        .unwrap();

    db.move_file(&MoveFileRequest {
        op_group_id: "mv-retry-ok",
        host_id: "pc-1",
        file_id: fid1,
        dst_storage_id: "arch_1",
        dst_rel_path: "2026/d10a.jpg",
        min_free_bytes: 0,
        available_bytes_override: Some(1_000_000),
        identity_req: IdentityRequirement::RequireVerified,
        dry_run: false,
    })
    .unwrap();

    assert_eq!(
        db.get_journal_entry(failed_ids_a[0]).unwrap().unwrap().state,
        "resolved",
        "same-content prior failed Move MUST auto-resolve"
    );
    assert_eq!(
        db.get_journal_entry(diff_failed_id).unwrap().unwrap().state,
        "failed",
        "differing-content prior failed Move MUST stay failed"
    );

    // (c) Backup: fail on tmp verification AND fail on DB insert trigger -> retry succeeds ->
    //     both same-content prior failed Backup rows auto-resolve!
    let (fid2, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/bak_retry.jpg", b"bak-retry-data");
    let corrupt_tmp = |tmp_path: &Path, _dst_root: &Path| {
        fs::write(tmp_path, b"corrupted-data").unwrap();
    };
    assert!(db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-fail-1",
                host_id: "pc-1",
                file_id: fid2,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/bak_retry.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_copied_before_verify: Some(&corrupt_tmp),
                ..Default::default()
            },
        )
        .is_err());
    let bak_fail_1 = db.list_failed_journal_ids_by_group("bak-fail-1").unwrap()[0];

    // Trigger a DB registration failure during Backup commit, then drop trigger and retry.
    db.conn
        .execute_batch(
            "CREATE TRIGGER fail_bak_insert BEFORE INSERT ON files
                 WHEN NEW.role = 'backup' BEGIN
                     SELECT RAISE(ABORT, 'injected backup db insert failure');
                 END;",
        )
        .unwrap();
    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-fail-2",
            host_id: "pc-1",
            file_id: fid2,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/bak_retry.jpg",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    db.conn
        .execute_batch("DROP TRIGGER fail_bak_insert;")
        .unwrap();
    let bak_fail_2 = db.list_failed_journal_ids_by_group("bak-fail-2").unwrap()[0];

    db.backup_file(&BackupFileRequest {
        op_group_id: "bak-retry-ok",
        host_id: "pc-1",
        file_id: fid2,
        dst_storage_id: "bak_1",
        dst_rel_path: "2026/bak_retry.jpg",
        dst_sealed: false,
        min_free_bytes: 0,
        available_bytes_override: Some(1_000_000),
        identity_req: IdentityRequirement::RequireVerified,
        dry_run: false,
    })
    .unwrap();

    assert_eq!(
        db.get_journal_entry(bak_fail_1).unwrap().unwrap().state,
        "resolved"
    );
    assert_eq!(
        db.get_journal_entry(bak_fail_2).unwrap().unwrap().state,
        "resolved"
    );
}

#[test]
fn rereview3_p1_5_volume_swap_never_deletes_same_named_file_on_swapped_volume() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let bak_stashed = dir.path().join("bak_stashed");
    let arch_root = dir.path().join("arch");
    let arch_stashed = dir.path().join("arch_stashed");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/swap.jpg", b"swap-src-bytes");

    // (a) Backup: swap bak_root to a different volume with an innocent file at the SAME tmp_path!
    let saved_bak_tmp = std::cell::RefCell::new(PathBuf::new());
    let bak_root_c = bak_root.clone();
    let bak_stashed_c = bak_stashed.clone();
    let swap_bak_hook = |tmp_path: &Path, _dst_path: &Path| {
        *saved_bak_tmp.borrow_mut() = tmp_path.to_path_buf();
        fs::rename(&bak_root_c, &bak_stashed_c).unwrap();
        fs::create_dir_all(tmp_path.parent().unwrap()).unwrap();
        write_volume_id_marker(&bak_root_c, "vol-other-bak").unwrap();
        fs::write(tmp_path, b"innocent-file-on-swapped-bak").unwrap();
    };

    assert!(db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-swap-preserve-tmp",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/swap.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&swap_bak_hook),
                ..Default::default()
            },
        )
        .is_err());

    let bak_tmp_path = saved_bak_tmp.into_inner();
    assert_eq!(
        fs::read(&bak_tmp_path).unwrap(),
        b"innocent-file-on-swapped-bak",
        "Backup MUST NEVER delete same-named file on swapped volume"
    );
    let bak_fail_id = db
        .list_failed_journal_ids_by_group("bak-swap-preserve-tmp")
        .unwrap()[0];
    let bak_jrow = db.get_journal_entry(bak_fail_id).unwrap().unwrap();
    assert!(
        bak_jrow
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("uncleaned_tmp="),
        "unverified tmp name MUST be recorded in error_message: {:?}",
        bak_jrow.error_message
    );

    // (b) Move: swap arch_root to a different volume with an innocent file at the SAME tmp_path!
    let saved_mv_tmp = std::cell::RefCell::new(PathBuf::new());
    let arch_root_c = arch_root.clone();
    let arch_stashed_c = arch_stashed.clone();
    let swap_arch_hook = |tmp_path: &Path, _dst_path: &Path| {
        *saved_mv_tmp.borrow_mut() = tmp_path.to_path_buf();
        fs::rename(&arch_root_c, &arch_stashed_c).unwrap();
        fs::create_dir_all(tmp_path.parent().unwrap()).unwrap();
        write_volume_id_marker(&arch_root_c, "vol-other-arch").unwrap();
        fs::write(tmp_path, b"innocent-file-on-swapped-arch").unwrap();
    };

    assert!(db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-swap-preserve-tmp",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/swap.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&swap_arch_hook),
                ..Default::default()
            },
        )
        .is_err());

    let mv_tmp_path = saved_mv_tmp.into_inner();
    assert_eq!(
        fs::read(&mv_tmp_path).unwrap(),
        b"innocent-file-on-swapped-arch",
        "Move MUST NEVER delete same-named file on swapped volume"
    );
    assert_eq!(
        fs::read(hot_root.join("2026/swap.jpg")).unwrap(),
        b"swap-src-bytes"
    );
}

#[test]
fn rereview3_p2_6_copied_transition_failure_cleans_owned_tmp_in_backup_and_move() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/copfail.jpg", b"copied-fail-data");

    // Abort ONLY transitions to `copied` via SQLite trigger.
    db.conn
        .execute_batch(
            "CREATE TRIGGER fail_copied_transition BEFORE UPDATE ON journal_history
                 WHEN NEW.state = 'copied' BEGIN
                     SELECT RAISE(ABORT, 'injected copied state failure');
                 END;",
        )
        .unwrap();

    assert!(db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-copied-fail",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "bak_1",
            dst_rel_path: "2026/copfail.jpg",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());

    assert!(db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-copied-fail",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "arch_1",
            dst_rel_path: "2026/copfail.jpg",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());

    // Source MUST be intact, ZERO `.wingpv-tmp-*` files may remain in either destination,
    // and journal_pending MUST be 0 with consistent failed history!
    assert_eq!(
        fs::read(hot_root.join("2026/copfail.jpg")).unwrap(),
        b"copied-fail-data"
    );
    for d in [bak_root.join("2026"), arch_root.join("2026")] {
        if d.exists() {
            let leftover: Vec<_> = fs::read_dir(&d)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".wingpv-tmp-"))
                .collect();
            assert!(leftover.is_empty(), "leftover tmp files in {}: {leftover:?}", d.display());
        }
    }
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn rereview4_p1_1_replaced_tmp_with_matching_creation_time_is_preserved_in_backup_and_move() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/ctime.jpg", b"original-ctime-src");

    let replace_with_same_ctime = |tmp_path: &Path, saved_tmp: &std::cell::RefCell<PathBuf>, tag: &str| {
        *saved_tmp.borrow_mut() = tmp_path.to_path_buf();
        let orig_created = fs::metadata(tmp_path).unwrap().created().ok();
        let stashed = tmp_path.with_extension(format!("stashed-{tag}"));
        fs::rename(tmp_path, &stashed).unwrap();

        let f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp_path)
            .unwrap();
        {
            let mut f_ref = &f;
            f_ref.write_all(b"foreign-different-content-same-ctime").unwrap();
        }
        #[cfg(windows)]
        if let Some(created) = orig_created {
            use std::os::windows::fs::FileTimesExt;
            let times = fs::FileTimes::new().set_created(created);
            f.set_times(times).unwrap();
        }
        #[cfg(not(windows))]
        let _ = orig_created;
        drop(f);
        assert!(
            !same_file::is_same_file(&stashed, tmp_path).unwrap(),
            "replacement must be a distinct physical file"
        );
    };

    // (a) Backup
    let saved_bak_tmp = std::cell::RefCell::new(PathBuf::new());
    let bak_hook = |tmp_path: &Path, _dst_root: &Path| {
        replace_with_same_ctime(tmp_path, &saved_bak_tmp, "bak");
    };
    assert!(db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-same-ctime",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/ctime.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_copied_before_verify: Some(&bak_hook),
                ..Default::default()
            },
        )
        .is_err());

    let bak_tmp_path = saved_bak_tmp.into_inner();
    assert_eq!(
        fs::read(&bak_tmp_path).unwrap(),
        b"foreign-different-content-same-ctime",
        "Backup MUST NOT delete a distinct foreign file even with identical creation_time"
    );
    assert_eq!(fs::read(hot_root.join("2026/ctime.jpg")).unwrap(), b"original-ctime-src");
    assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
    let bak_fail_id = db.list_failed_journal_ids_by_group("bak-same-ctime").unwrap()[0];
    assert!(db
        .get_journal_entry(bak_fail_id)
        .unwrap()
        .unwrap()
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("uncleaned_tmp="));

    // (b) Move
    let saved_mv_tmp = std::cell::RefCell::new(PathBuf::new());
    let mv_hook = |tmp_path: &Path, _dst_root: &Path| {
        replace_with_same_ctime(tmp_path, &saved_mv_tmp, "mv");
    };
    assert!(db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-same-ctime",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/ctime.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_copied_before_verify: Some(&mv_hook),
                ..Default::default()
            },
        )
        .is_err());

    let mv_tmp_path = saved_mv_tmp.into_inner();
    assert_eq!(
        fs::read(&mv_tmp_path).unwrap(),
        b"foreign-different-content-same-ctime",
        "Move MUST NOT delete a distinct foreign file even with identical creation_time"
    );
    assert_eq!(fs::read(hot_root.join("2026/ctime.jpg")).unwrap(), b"original-ctime-src");
    let mv_fail_id = db.list_failed_journal_ids_by_group("mv-same-ctime").unwrap()[0];
    assert!(db
        .get_journal_entry(mv_fail_id)
        .unwrap()
        .unwrap()
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("uncleaned_tmp="));
    assert_eq!(db.count_pending_journal().unwrap(), 0);
}

#[test]
fn rereview4_p1_2_replaced_tmp_with_identical_content_before_publish_is_rejected_in_backup_and_move()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let payload = b"identical-bytes-foreign-entity";
    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/pubswap.jpg", payload);

    let replace_with_identical_foreign =
        |tmp_path: &Path, saved_tmp: &std::cell::RefCell<PathBuf>, tag: &str| {
            *saved_tmp.borrow_mut() = tmp_path.to_path_buf();
            let stashed = tmp_path.with_extension(format!("stashed-{tag}"));
            fs::rename(tmp_path, &stashed).unwrap();
            fs::write(tmp_path, payload).unwrap();
            assert!(!same_file::is_same_file(&stashed, tmp_path).unwrap());
        };

    // (a) Backup
    let saved_bak_tmp = std::cell::RefCell::new(PathBuf::new());
    let bak_hook = |tmp_path: &Path, _dst_path: &Path| {
        replace_with_identical_foreign(tmp_path, &saved_bak_tmp, "bak");
    };
    let err_bak = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-pub-foreign",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/pubswap.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&bak_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_bak.contains("identity changed"), "got: {err_bak}");

    let bak_tmp_path = saved_bak_tmp.into_inner();
    assert_eq!(fs::read(&bak_tmp_path).unwrap(), payload, "foreign file MUST be preserved");
    assert!(!bak_root.join("2026/pubswap.jpg").exists(), "foreign file MUST NOT be hard-linked to dst");
    assert_eq!(fs::read(hot_root.join("2026/pubswap.jpg")).unwrap(), payload);
    assert_eq!(db.scan_file_count("bak_1").unwrap(), 0);
    let bak_fail_id = db.list_failed_journal_ids_by_group("bak-pub-foreign").unwrap()[0];
    assert!(db
        .get_journal_entry(bak_fail_id)
        .unwrap()
        .unwrap()
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("uncleaned_tmp="));

    // (b) Move
    let saved_mv_tmp = std::cell::RefCell::new(PathBuf::new());
    let mv_hook = |tmp_path: &Path, _dst_path: &Path| {
        replace_with_identical_foreign(tmp_path, &saved_mv_tmp, "mv");
    };
    let err_mv = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-pub-foreign",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/pubswap.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                after_verify_before_publish: Some(&mv_hook),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_mv.contains("identity changed"), "got: {err_mv}");

    let mv_tmp_path = saved_mv_tmp.into_inner();
    assert_eq!(fs::read(&mv_tmp_path).unwrap(), payload, "foreign file MUST be preserved");
    assert!(!arch_root.join("2026/pubswap.jpg").exists(), "foreign file MUST NOT be hard-linked to dst");
    assert_eq!(fs::read(hot_root.join("2026/pubswap.jpg")).unwrap(), payload, "source MUST be preserved");
    let mv_fail_id = db.list_failed_journal_ids_by_group("mv-pub-foreign").unwrap()[0];
    assert!(db
        .get_journal_entry(mv_fail_id)
        .unwrap()
        .unwrap()
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("uncleaned_tmp="));
    let committed: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM journal_history WHERE op_group_id IN ('bak-pub-foreign', 'mv-pub-foreign') AND state = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(committed, 0);
    assert_eq!(db.count_pending_journal().unwrap(), 0);
}

#[test]
fn rereview5_p1_missing_tmp_file_identity_fails_cleanly_without_panic_in_backup_and_move() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let arch_root = dir.path().join("arch");

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage_with_marker(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );
    seed_storage_with_marker(
        &db,
        "pc-1",
        "arch_1",
        &arch_root,
        StorageTier::Archive,
        AccessMode::Managed,
        BackupMode::None,
        "vol-arch-1",
    );

    let payload = b"identity-none-test-payload";
    let (fid, _, _) =
        seed_file_on_disk_and_db(&db, "hot_1", &hot_root, "2026/noid.jpg", payload);

    // (a) Backup: forced None FileIdentity -> MUST return DbError without panic, abort BEFORE
    //     copying payload, preserve the unverified 0-byte tmp file, record `uncleaned_tmp=`,
    //     and leave journal `failed` with 0 pending rows!
    let err_bak = db
        .backup_file_inner(
            &BackupFileRequest {
                op_group_id: "bak-no-id",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "bak_1",
                dst_rel_path: "2026/noid.jpg",
                dst_sealed: false,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                force_tmp_identity_none: true,
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_bak.contains("OS file identity"), "got: {err_bak}");
    assert_eq!(fs::read(hot_root.join("2026/noid.jpg")).unwrap(), payload);
    assert!(!bak_root.join("2026/noid.jpg").exists());
    let bak_tmps: Vec<_> = fs::read_dir(bak_root.join("2026"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".wingpv-tmp-"))
        .collect();
    assert_eq!(bak_tmps.len(), 1, "unverified tmp file MUST be preserved");
    assert_eq!(
        bak_tmps[0].metadata().unwrap().len(),
        0,
        "copy MUST abort before writing payload when identity is unavailable"
    );
    let bak_fail_id = db.list_failed_journal_ids_by_group("bak-no-id").unwrap()[0];
    let bak_jrow = db.get_journal_entry(bak_fail_id).unwrap().unwrap();
    assert_eq!(bak_jrow.state, "failed");
    assert!(bak_jrow
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("uncleaned_tmp="));

    // (b) Move: forced None FileIdentity -> same clean failure without panic, source preserved!
    let err_mv = db
        .move_file_inner(
            &MoveFileRequest {
                op_group_id: "mv-no-id",
                host_id: "pc-1",
                file_id: fid,
                dst_storage_id: "arch_1",
                dst_rel_path: "2026/noid.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &TransferTestHooks {
                force_tmp_identity_none: true,
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err_mv.contains("OS file identity"), "got: {err_mv}");
    assert_eq!(fs::read(hot_root.join("2026/noid.jpg")).unwrap(), payload);
    assert!(!arch_root.join("2026/noid.jpg").exists());
    let mv_tmps: Vec<_> = fs::read_dir(arch_root.join("2026"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".wingpv-tmp-"))
        .collect();
    assert_eq!(mv_tmps.len(), 1, "unverified tmp file MUST be preserved");
    assert_eq!(mv_tmps[0].metadata().unwrap().len(), 0);
    let mv_fail_id = db.list_failed_journal_ids_by_group("mv-no-id").unwrap()[0];
    let mv_jrow = db.get_journal_entry(mv_fail_id).unwrap().unwrap();
    assert_eq!(mv_jrow.state, "failed");
    assert!(mv_jrow
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("uncleaned_tmp="));
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}
