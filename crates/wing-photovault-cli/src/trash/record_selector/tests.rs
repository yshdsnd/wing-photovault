use std::path::PathBuf;

use tempfile::tempdir;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{
    AccessMode, BackupMode, FileRole, HashAlgorithm, MediaKind, MediaType, StorageStatus,
    StorageTier,
};
use wing_photovault_db::{
    Database, QuarantineRecordInput, RestoreCommitMode, TrashRecordInput, UpsertFileInput,
};

use super::*;
use crate::trash::restore_destination::ResolvedRestoreDest;

fn seed_db_with_records() -> (tempfile::TempDir, Database, i64, i64) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("hot");
    std::fs::create_dir_all(&root).unwrap();

    let mut db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let cfg = StorageConfig {
        id: "ssd_hot".into(),
        root: root.clone(),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some("pc".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: Some(100),
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&cfg, "h1", StorageStatus::Online).unwrap();
    let run = db.start_scan_run("ssd_hot", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "2026/a.jpg".into(),
                file_name: "a.jpg".into(),
                file_stem: "a".into(),
                ext: ".jpg".into(),
                byte_size: 100,
                mtime_ns: 1_000,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "hash_a".into(),
                partial_hash: None,
                metadata: None,
            },
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "2026/b.jpg".into(),
                file_name: "b.jpg".into(),
                file_stem: "b".into(),
                ext: ".jpg".into(),
                byte_size: 200,
                mtime_ns: 1_000,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "hash_b".into(),
                partial_hash: None,
                metadata: None,
            },
        ],
        run,
    )
    .unwrap();

    let row_a = db
        .resolve_delete_candidates(&[], &[], Some(("ssd_hot", "2026/a.jpg")), None)
        .unwrap()
        .pop()
        .expect("seeded 2026/a.jpg");
    let row_b = db
        .resolve_delete_candidates(&[], &[], Some(("ssd_hot", "2026/b.jpg")), None)
        .unwrap()
        .pop()
        .expect("seeded 2026/b.jpg");

    let qid = db
        .commit_quarantine_record(&QuarantineRecordInput {
            file_id: row_a.file_id,
            asset_id: row_a.asset_id,
            content_id: row_a.content_id.unwrap(),
            orig_storage_id: "ssd_hot".into(),
            orig_rel_path: row_a.rel_path.clone(),
            orig_role: "original".into(),
            quarantine_path: root.join(".wing-quarantine/2026/a.jpg").to_string_lossy().into_owned(),
            hash_algo: "blake3".into(),
            hash_hex: "hash_a".into(),
            byte_size: 100,
            reason: "test".into(),
        })
        .unwrap();

    let tid = db
        .commit_trash_record(
            &TrashRecordInput {
                file_id: row_b.file_id,
                asset_id: row_b.asset_id,
                content_id: row_b.content_id.unwrap(),
                orig_storage_id: "ssd_hot".into(),
                orig_rel_path: row_b.rel_path.clone(),
                orig_role: "original".into(),
                trash_path: root.join(".wing-trash/2026/b.jpg").to_string_lossy().into_owned(),
                hash_algo: "blake3".into(),
                hash_hex: "hash_b".into(),
                byte_size: 200,
                reason: "test".into(),
                is_last_copy: true,
                expires_at: None,
            },
            None,
        )
        .unwrap();

    (dir, db, qid, tid)
}

#[test]
fn shared_selectors_handle_id_spec_all_missing_and_status_mismatch() {
    let (_dir, mut db, qid, tid) = seed_db_with_records();

    // ID spec & --all return active records
    let q_by_id = select_active_quarantine_records(&db, Some(&qid.to_string()), false).unwrap();
    assert_eq!(q_by_id.len(), 1);
    assert_eq!(q_by_id[0].id, qid);
    let q_all = select_active_quarantine_records(&db, None, true).unwrap();
    assert_eq!(q_all.len(), 1);

    let t_by_id = select_active_trash_records_by_spec(&db, &tid.to_string()).unwrap();
    assert_eq!(t_by_id.len(), 1);
    assert_eq!(t_by_id[0].id, tid);

    // Missing IDs fail closed
    assert!(select_active_quarantine_records(&db, Some("999"), false)
        .unwrap_err()
        .to_string()
        .contains("not found"));
    assert!(select_active_trash_records_by_spec(&db, "999")
        .unwrap_err()
        .to_string()
        .contains("not found"));

    // Status mismatch after restore/purge fails closed with exact state message, and --all returns empty
    db.commit_quarantine_restore_ex(qid, &RestoreCommitMode::Original, None)
        .unwrap();
    assert!(select_active_quarantine_records(&db, Some(&qid.to_string()), false)
        .unwrap_err()
        .to_string()
        .contains("is already 'restored'"));
    assert!(select_active_quarantine_records(&db, None, true)
        .unwrap()
        .is_empty());

    db.commit_trash_restore_ex(tid, &RestoreCommitMode::Original, None)
        .unwrap();
    assert!(select_active_trash_records_by_spec(&db, &tid.to_string())
        .unwrap_err()
        .to_string()
        .contains("is already 'restored'"));
}

#[test]
fn resolved_restore_dest_helpers_preserve_detail_journal_and_commit_mode() {
    let orig = ResolvedRestoreDest {
        abs_path: PathBuf::from("/vault/2026/a.jpg"),
        vault_target: Some(("ssd_hot".into(), "2026/a.jpg".into())),
        is_alternate_dest: false,
        conflict_renamed: false,
    };
    assert_eq!(orig.detail_note(), None);
    assert_eq!(
        orig.journal_dst_fields(),
        (Some("ssd_hot".into()), Some("2026/a.jpg".into()))
    );
    assert!(matches!(orig.commit_mode(100), RestoreCommitMode::Original));

    let ext = ResolvedRestoreDest {
        abs_path: PathBuf::from("/rescue/a_1.jpg"),
        vault_target: None,
        is_alternate_dest: true,
        conflict_renamed: true,
    };
    let note = ext.detail_note().unwrap();
    assert!(note.contains("(external)"));
    assert!(note.contains("(renamed on conflict)"));
    assert_eq!(
        ext.journal_dst_fields(),
        (None, Some("/rescue/a_1.jpg".into()))
    );
    assert!(matches!(ext.commit_mode(100), RestoreCommitMode::External));
}
