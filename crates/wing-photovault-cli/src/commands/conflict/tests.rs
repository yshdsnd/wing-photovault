use std::path::{Path, PathBuf};

use super::execute::{
    build_renamed_rel_path, execute_conflict_rename_pair, execute_conflict_use_backup_pair,
};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{
    AccessMode, BackupMode, FileRole, HashAlgorithm, MediaKind, MediaType, StorageStatus, StorageTier,
};
use wing_photovault_db::{ConflictFileDetail, Database, JournalFilter, UpsertFileInput};

fn mk_storage(id: &str, root: PathBuf, tier: StorageTier, bm: BackupMode) -> StorageConfig {
    StorageConfig {
        id: id.to_string(),
        root,
        media: MediaType::Ssd,
        tier,
        access_mode: if bm == BackupMode::External {
            AccessMode::ReadOnly
        } else {
            AccessMode::Managed
        },
        backup_mode: bm,
        failure_domain: Some(id.to_string()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    }
}

fn seed_pair(
    db: &mut Database,
    hot_root: &Path,
    bak_root: &Path,
    rel: &str,
    src_bytes: &[u8],
    dst_bytes: &[u8],
) -> (PathBuf, PathBuf, ConflictFileDetail, ConflictFileDetail) {
    let src_abs = hot_root.join(rel);
    let dst_abs = bak_root.join(rel);
    std::fs::create_dir_all(src_abs.parent().unwrap()).unwrap();
    std::fs::create_dir_all(dst_abs.parent().unwrap()).unwrap();
    std::fs::write(&src_abs, src_bytes).unwrap();
    std::fs::write(&dst_abs, dst_bytes).unwrap();

    let src_hash = hash_file(&src_abs, HashAlgorithm::Blake3, false)
        .unwrap()
        .hash_hex;
    let dst_hash = hash_file(&dst_abs, HashAlgorithm::Blake3, false)
        .unwrap()
        .hash_hex;
    let r_hot = db.start_scan_run("hot", "full").unwrap();
    let r_bak = db.start_scan_run("bak", "full").unwrap();
    let file_name = rel.rsplit('/').next().unwrap().to_string();
    let file_stem = file_name.split('.').next().unwrap().to_string();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "hot".into(),
            rel_path: rel.into(),
            file_name: file_name.clone(),
            file_stem: file_stem.clone(),
            ext: ".jpg".into(),
            byte_size: src_bytes.len() as u64,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: src_hash,
            partial_hash: None,
            metadata: None,
        }],
        r_hot,
    )
    .unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "bak".into(),
            rel_path: rel.into(),
            file_name,
            file_stem,
            ext: ".jpg".into(),
            byte_size: dst_bytes.len() as u64,
            mtime_ns: 200,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Backup,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: dst_hash,
            partial_hash: None,
            metadata: None,
        }],
        r_bak,
    )
    .unwrap();

    let src_detail = db.get_file_conflict_detail("hot", rel).unwrap().unwrap();
    let dst_detail = db.get_file_conflict_detail("bak", rel).unwrap().unwrap();
    (src_abs, dst_abs, src_detail, dst_detail)
}

#[test]
fn shared_conflict_executors_handle_use_backup_rename_and_failure_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    let q_root = dir.path().join("quarantine");
    std::fs::create_dir_all(&hot_root).unwrap();
    std::fs::create_dir_all(&bak_root).unwrap();
    std::fs::create_dir_all(&q_root).unwrap();

    let mut db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let hot = mk_storage("hot", hot_root.clone(), StorageTier::Hot, BackupMode::None);
    let bak = mk_storage("bak", bak_root.clone(), StorageTier::Backup, BackupMode::External);
    db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
    db.upsert_storage(&bak, "h1", StorageStatus::Online).unwrap();

    // 1. use-backup happy path: old src moved to quarantine, dst copied to src, DB + journal committed
    let (src1, dst1, sd1, dd1) = seed_pair(&mut db, &hot_root, &bak_root, "2024/A.JPG", b"small-src", b"full-backup-original");
    let q1 = q_root.join("g1/hot/2024/A.JPG");
    let qrec_id = execute_conflict_use_backup_pair(
        &mut db,
        "h1",
        HashAlgorithm::Blake3,
        "g1",
        "hot",
        "2024/A.JPG",
        &src1,
        &sd1,
        "bak",
        "2024/A.JPG",
        &dst1,
        &dd1,
        &q1,
        None,
        None,
    )
    .unwrap();
    assert!(qrec_id > 0);
    assert_eq!(std::fs::read(&src1).unwrap(), b"full-backup-original");
    assert_eq!(std::fs::read(&q1).unwrap(), b"small-src");
    let updated1 = db.get_file_conflict_detail("hot", "2024/A.JPG").unwrap().unwrap();
    assert_eq!(updated1.content_id, dd1.content_id);

    // 2. Quarantine copy collision (different content already at quarantine_abs) -> fails closed,
    //    marks journal failed, leaves src untouched
    let (src2, dst2, sd2, dd2) = seed_pair(&mut db, &hot_root, &bak_root, "2024/B.JPG", b"src-b", b"bak-b-full");
    let q2 = q_root.join("g2/hot/2024/B.JPG");
    std::fs::create_dir_all(q2.parent().unwrap()).unwrap();
    std::fs::write(&q2, b"conflicting-quarantine-file").unwrap();
    assert!(execute_conflict_use_backup_pair(
        &mut db,
        "h1",
        HashAlgorithm::Blake3,
        "g2",
        "hot",
        "2024/B.JPG",
        &src2,
        &sd2,
        "bak",
        "2024/B.JPG",
        &dst2,
        &dd2,
        &q2,
        None,
        None,
    )
    .is_err());
    assert_eq!(std::fs::read(&src2).unwrap(), b"src-b");
    let failed_rows = db
        .list_journal_entries(&JournalFilter {
            state: Some("failed".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(failed_rows.iter().any(|r| r.op_group_id == "g2"));

    // 3. rename happy path & TOCTOU destination-exists refusal
    let (src3, _, sd3, _) = seed_pair(&mut db, &hot_root, &bak_root, "2024/C.JPG", b"src-c", b"bak-c");
    let (new_rel, new_name, new_stem) = build_renamed_rel_path("2024/C.JPG", "_local").unwrap();
    let new_abs = hot_root.join(&new_rel);
    // Pre-create destination to simulate TOCTOU race -> must fail and mark journal failed
    std::fs::write(&new_abs, b"occupied").unwrap();
    assert!(execute_conflict_rename_pair(
        &mut db,
        "h1",
        "g3-race",
        "hot",
        "2024/C.JPG",
        &src3,
        &sd3,
        &new_rel,
        &new_name,
        &new_stem,
        &new_abs,
        None,
    )
    .is_err());
    assert!(db
        .list_journal_entries(&JournalFilter {
            state: Some("failed".into()),
            ..Default::default()
        })
        .unwrap()
        .iter()
        .any(|row| row.op_group_id == "g3-race"));
    assert_eq!(std::fs::read(&src3).unwrap(), b"src-c");
    assert_eq!(std::fs::read(&new_abs).unwrap(), b"occupied");

    // Remove blocker -> rename succeeds and updates DB
    std::fs::remove_file(&new_abs).unwrap();
    execute_conflict_rename_pair(
        &mut db,
        "h1",
        "g3-ok",
        "hot",
        "2024/C.JPG",
        &src3,
        &sd3,
        &new_rel,
        &new_name,
        &new_stem,
        &new_abs,
        None,
    )
    .unwrap();
    assert!(!src3.exists());
    assert_eq!(std::fs::read(&new_abs).unwrap(), b"src-c");
    assert!(db.get_file_conflict_detail("hot", &new_rel).unwrap().is_some());
}
