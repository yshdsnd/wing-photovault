use super::*;
use std::path::PathBuf;
use wing_photovault_core::model::{
    AccessMode, BackupMode, ExtractedMetadata, FileRole, HashAlgorithm, MediaKind, MediaType,
    StorageStatus,
};
use wing_photovault_db::UpsertFileInput;

fn mk_storage(id: &str, tier: StorageTier, backup_mode: BackupMode) -> StorageConfig {
    StorageConfig {
        id: id.to_string(),
        root: PathBuf::from(format!("/tmp/{id}")),
        media: MediaType::Ssd,
        tier,
        access_mode: if backup_mode == BackupMode::External {
            AccessMode::ReadOnly
        } else {
            AccessMode::Managed
        },
        backup_mode,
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

fn mk_file(sid: &str, rel: &str, hash: &str, captured: &str, role: FileRole) -> UpsertFileInput {
    UpsertFileInput {
        storage_id: sid.to_string(),
        rel_path: rel.to_string(),
        file_name: rel.rsplit('/').next().unwrap().to_string(),
        file_stem: rel.rsplit('/').next().unwrap().split('.').next().unwrap().to_string(),
        ext: ".jpg".to_string(),
        byte_size: 2048,
        mtime_ns: 100,
        ctime_ns: None,
        media_kind: MediaKind::Image,
        format: "jpeg".to_string(),
        role,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash.to_string(),
        partial_hash: None,
        metadata: Some(ExtractedMetadata {
                extractor: "fixture".into(),
            captured_at: Some(captured.to_string()),
            ..Default::default()
        }),
    }
}

#[test]
fn plan_single_move_matches_across_repeated_eval_and_cascade_step_never_widens() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let hot = mk_storage("hot", StorageTier::Hot, BackupMode::None);
    let warm = mk_storage("warm", StorageTier::Warm, BackupMode::None);
    let bak = mk_storage("bak", StorageTier::Backup, BackupMode::External);
    db.upsert_storage(&hot, "h1", StorageStatus::Online).unwrap();
    db.upsert_storage(&warm, "h1", StorageStatus::Online).unwrap();
    db.upsert_storage(&bak, "h1", StorageStatus::Online).unwrap();

    let r_hot = db.start_scan_run("hot", "full").unwrap();
    let r_bak = db.start_scan_run("bak", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            mk_file("hot", "2024/2024_01_01/A.JPG", "h_a", "2024-01-01T10:00:00", FileRole::Original),
            mk_file("hot", "2024/2024_01_01/B.JPG", "h_b", "2024-01-01T10:01:00", FileRole::Original),
        ],
        r_hot,
    )
    .unwrap();
    db.upsert_scanned_batch(
        &[
            mk_file("bak", "2024/2024_01_01/A.JPG", "h_a", "2024-01-01T10:00:00", FileRole::Backup),
            mk_file("bak", "2024/2024_01_01/B.JPG", "h_b", "2024-01-01T10:01:00", FileRole::Backup),
        ],
        r_bak,
    )
    .unwrap();

    let filter = MoveSelectionFilter {
        path_prefix: Some("2024/2024_01_01/A.JPG"),
        ..Default::default()
    };
    let p1 = plan_single_move(&db, &hot, "warm", &filter, None).unwrap();
    let p2 = plan_single_move(&db, &hot, "warm", &filter, None).unwrap();
    let ids1: Vec<i64> = p1.actionable.iter().map(|c| c.file_id).collect();
    let ids2: Vec<i64> = p2.actionable.iter().map(|c| c.file_id).collect();
    assert_eq!(ids1.len(), 1);
    assert_eq!(ids1, ids2);

    // Build a cascade step snapshotted to ONLY A.JPG's file_id inside folder 2024/2024_01_01.
    // Even though B.JPG is in the same folder and C.JPG is added later, plan_from_cascade_step
    // MUST stay strictly bound to the snapshotted file_ids (never widen to B or C).
    let step = CascadeMoveStep {
        stage: "hot->warm".to_string(),
        from_storage_id: "hot".to_string(),
        to_storage_id: "warm".to_string(),
        folder: "2024/2024_01_01".to_string(),
        files: 1,
        bytes: 2048,
        file_ids: ids1.clone(),
    };
    db.upsert_scanned_batch(
        &[mk_file("hot", "2024/2024_01_01/C.JPG", "h_c", "2024-01-01T10:02:00", FileRole::Original)],
        r_hot,
    )
    .unwrap();
    db.upsert_scanned_batch(
        &[mk_file("bak", "2024/2024_01_01/C.JPG", "h_c", "2024-01-01T10:02:00", FileRole::Backup)],
        r_bak,
    )
    .unwrap();

    let step_plan = plan_from_cascade_step(&db, &hot, &step, false, false).unwrap();
    let step_ids: Vec<i64> = step_plan.actionable.iter().map(|c| c.file_id).collect();
    assert_eq!(step_ids, ids1);
}
