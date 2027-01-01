use super::*;
use std::cell::Cell;
use std::fs;
use rusqlite::{params, OptionalExtension};
use tempfile::tempdir;
use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{
    AccessMode, BackupMode, ExtractedMetadata, FileRole, HashAlgorithm, MediaKind, MediaType,
    StorageTier,
};
use wing_photovault_core::volume::VOLUME_ID_FILENAME;

use crate::model::{JournalEntryInput, JournalOpType, JournalState, UpsertFileInput};
use crate::repo::file_ops::{hash_file_with_algo, split_rel_path_parts};
use crate::repo::storage::{require_storage_key, IdentityRequirement};
use crate::Database;

fn write_marker(root: &Path, vid: &str) {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join(VOLUME_ID_FILENAME), format!("{vid}\n")).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn seed_storage(
    db: &Database,
    host_id: &str,
    id: &str,
    root: &Path,
    tier: StorageTier,
    access_mode: AccessMode,
    backup_mode: BackupMode,
    vid: &str,
) -> i64 {
    write_marker(root, vid);
    let cfg = StorageConfig {
        id: id.to_string(),
        root: root.to_path_buf(),
        media: MediaType::Nvme,
        tier,
        access_mode,
        backup_mode,
        failure_domain: Some(format!("dom-{id}")),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: Some(vid.to_string()),
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    let sk = db.upsert_storage_config(&cfg, false).unwrap();
    db.upsert_storage_mount(id, host_id, root).unwrap();
    sk
}

fn seed_file(
    db: &Database,
    storage_id: &str,
    root: &Path,
    rel_path: &str,
    bytes: &[u8],
    camera_model: Option<&str>,
) -> (i64, i64, i64, String) {
    let full = root.join(rel_path);
    if let Some(p) = full.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(&full, bytes).unwrap();
    let (sz, hash) = hash_file_with_algo(&full, HashAlgorithm::Blake3).unwrap();
    let (file_name, file_stem, ext) = split_rel_path_parts(rel_path);
    let run_id = db.start_scan_run(storage_id, "full").unwrap();
    let metadata = camera_model.map(|cam| ExtractedMetadata {
        extractor: "test".into(),
        captured_at: Some("2026-06-01T12:00:00".into()),
        captured_subsec: None,
        captured_offset_minutes: Some(540),
        capture_time_origin: None,
        camera_make: Some("Canon".into()),
        camera_model: Some(cam.into()),
        camera_serial: None,
        lens_model_raw: None,
        lens_model: None,
        focal_length_mm: Some(50.0),
        focal_length_35mm: Some(50.0),
        f_number: Some(1.8),
        shutter_speed_s: Some(0.01),
        shutter_speed_str: Some("1/100".into()),
        iso: Some(100),
        exposure_bias: None,
        width: Some(6000),
        height: Some(4000),
        orientation: Some(1),
        gps_lat: None,
        gps_lon: None,
        duration_ms: None,
        fps: None,
        raw_json: None,
    });
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: storage_id.into(),
            rel_path: rel_path.into(),
            file_name,
            file_stem,
            ext,
            byte_size: sz,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.clone(),
            partial_hash: None,
            media_kind: MediaKind::Image,
            format: "jpg".into(),
            role: FileRole::Original,
            metadata,
        }],
        run_id,
    )
    .unwrap();
    let sk = require_storage_key(&db.conn, storage_id).unwrap();
    let (fid, cid, aid): (i64, i64, i64) = db
        .conn
        .query_row(
            "SELECT id, content_id, asset_id FROM files WHERE storage_key = ?1 AND rel_path = ?2",
            params![sk, rel_path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    (fid, cid, aid, hash)
}

#[test]
fn d9_1_history_and_entity_separation_same_legacy_id_and_quarantine_to_trash() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let (fid_t, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/t1.jpg", b"trash-one", None);
    let (fid_q, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/q1.jpg", b"quarantine-one", None);

    // dry_run=true MUST perform ZERO DB writes and create NO directories!
    let changes_before_dry = db.conn.total_changes();
    let dry_res = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "dry-put",
            host_id: "pc-1",
            file_id: fid_t,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/2026/t1.jpg",
            reason: "user delete",
            expires_ns: Some(2_000_000_000_000_000_000),
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: true,
        })
        .unwrap();
    assert!(dry_res.dry_run);
    assert_eq!(db.conn.total_changes(), changes_before_dry);
    assert!(!hot_root.join(".trash").exists());

    // Real Trash #1 and Quarantine #1 share legacy_id = 1 across distinct kinds!
    let out_t = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-t1",
            host_id: "pc-1",
            file_id: fid_t,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/2026/t1.jpg",
            reason: "user delete",
            expires_ns: Some(2_000_000_000_000_000_000),
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    let out_q = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-q1",
            host_id: "pc-1",
            file_id: fid_q,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".quarantine/2026/q1.jpg",
            reason: "duplicate",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert_eq!(out_t.legacy_id, Some(1));
    assert_eq!(out_q.legacy_id, Some(1));

    let hist_t = db
        .get_retention_history_by_legacy_id(RetentionKind::Trash, 1)
        .unwrap()
        .unwrap();
    let hist_q = db
        .get_retention_history_by_legacy_id(RetentionKind::Quarantine, 1)
        .unwrap()
        .unwrap();
    assert_ne!(hist_t.event_id, hist_q.event_id);
    assert_eq!(hist_t.original_path, "2026/t1.jpg");
    assert_eq!(hist_q.original_path, "2026/q1.jpg");

    // Exactly 1 `retained` row per active event, initialized with `observation = 'unknown'`.
    let active_all = db.list_active_retentions(None).unwrap();
    assert_eq!(active_all.len(), 2);
    assert!(active_all
        .iter()
        .all(|r| r.observation == RetentionObservation::Unknown));

    // Quarantine -> Trash closes Quarantine (`outcome = 'trashed'`, removes old retained)
    // and opens Trash legacy_id = 2 with initial `observation = 'unknown'`.
    let q2t = db
        .move_quarantine_to_trash(&QuarantineToTrashRequest {
            op_group_id: "q2t-1",
            host_id: "pc-1",
            quarantine_event_id: hist_q.event_id,
            new_trash_held_rel_path: ".trash/2026/q1.jpg",
            reason: "moved from quarantine",
            expires_ns: Some(2_000_000_000_000_000_000),
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert_eq!(q2t.new_trash_legacy_id, Some(2));
    let closed_q = db.get_retention_history(hist_q.event_id).unwrap().unwrap();
    assert_eq!(closed_q.outcome, Some(RetentionOutcome::Trashed));
    assert!(db.get_active_retention(hist_q.event_id).unwrap().is_none());
    let new_t_event_id = q2t.new_trash_event_id.unwrap();
    let new_t_active = db.get_active_retention(new_t_event_id).unwrap().unwrap();
    assert_eq!(new_t_active.observation, RetentionObservation::Unknown);

    // Re-running quarantine_to_trash on the closed event MUST be rejected (no dup, no reuse)!
    assert!(db
        .move_quarantine_to_trash(&QuarantineToTrashRequest {
            op_group_id: "q2t-rerun",
            host_id: "pc-1",
            quarantine_event_id: hist_q.event_id,
            new_trash_held_rel_path: ".trash/2026/q1_dup.jpg",
            reason: "rerun",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());

    // Permanently delete Trash #1 (with allow_last_copy=true): removes retained, keeps history!
    let del = db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-t1",
            host_id: "pc-1",
            event_id: hist_t.event_id,
            allow_last_copy: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(del, DeleteRetainedOutcome::Deleted { dry_run: false, .. }));
    assert!(db.get_active_retention(hist_t.event_id).unwrap().is_none());
    let hist_t_after = db.get_retention_history(hist_t.event_id).unwrap().unwrap();
    assert_eq!(hist_t_after.outcome, Some(RetentionOutcome::Deleted));
    assert!(hist_t_after.deleted.is_some());
    assert_eq!(hist_t_after.original_path, "2026/t1.jpg");
    assert!(!hot_root.join(".trash/2026/t1.jpg").exists());
}

#[test]
fn d9_2_source_file_id_and_path_reuse_plus_merged_asset_membership() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    // (a) Source File ID deleted after retention -> restores cleanly as new `files` row
    //     without relying on historical `source_file`, preserving history snapshot.
    let (fid_gone, cid_gone, aid_gone, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/gone.jpg", b"gone-payload", None);
    let ev_gone = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-gone",
            host_id: "pc-1",
            file_id: fid_gone,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/2026/gone.jpg",
            reason: "test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    db.conn
        .execute("DELETE FROM files WHERE id = ?1", params![fid_gone])
        .unwrap();

    let res_gone = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-gone",
            host_id: "pc-1",
            event_id: ev_gone,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    let RestoreRetainedOutcome::Restored {
        restored_file_id: Some(new_fid),
        asset_id: restored_aid,
        restore_role,
        ..
    } = res_gone
    else {
        panic!("expected Restored, got {res_gone:?}");
    };
    assert_ne!(new_fid, fid_gone);
    assert_eq!(restored_aid, Some(aid_gone));
    assert_eq!(restore_role, "original");
    assert_eq!(fs::read(hot_root.join("2026/gone.jpg")).unwrap(), b"gone-payload");
    let h_gone = db.get_retention_history(ev_gone).unwrap().unwrap();
    assert_eq!(h_gone.source_file, Some(fid_gone));
    assert_eq!(h_gone.source_content, Some(cid_gone));

    // (b) Original path reused by a DIFFERENT file (same path, different content_id):
    //     restore MUST report conflict and leave the live file & history snapshot untouched!
    let (fid_reused, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/reused.jpg", b"old-reused-bytes", None);
    let ev_reused = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-reused",
            host_id: "pc-1",
            file_id: fid_reused,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".quarantine/2026/reused.jpg",
            reason: "dup",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    let (live_new_fid, live_new_cid, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/reused.jpg", b"brand-new-live-photo", None);
    let conf = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-reused",
            host_id: "pc-1",
            event_id: ev_reused,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(conf, RestoreRetainedOutcome::Conflict { .. }), "got {conf:?}");
    assert_eq!(fs::read(hot_root.join("2026/reused.jpg")).unwrap(), b"brand-new-live-photo");
    let cur_cid: i64 = db
        .conn
        .query_row("SELECT content_id FROM files WHERE id = ?1", params![live_new_fid], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(cur_cid, live_new_cid);

    // (c) Asset merged while retained: `retained.asset_id` cascades to target Asset, and
    //     restoration assigns the CURRENT merged Asset ID while history keeps `source_asset`!
    let (fid_m1, _, aid_m1, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/m1.jpg", b"merge-src-file", Some("EOS R5"));
    let (_, _, aid_target, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/m2.jpg", b"merge-target-file", Some("EOS R5"));
    let ev_m1 = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-m1",
            host_id: "pc-1",
            file_id: fid_m1,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/2026/m1.jpg",
            reason: "test merge",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    db.merge_assets(aid_m1, aid_target).unwrap();
    assert_eq!(
        db.get_active_retention(ev_m1).unwrap().unwrap().asset_id,
        Some(aid_target),
        "retained.asset_id must cascade to merged asset"
    );
    let res_m1 = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-m1",
            host_id: "pc-1",
            event_id: ev_m1,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    let RestoreRetainedOutcome::Restored {
        restored_file_id: Some(restored_fid),
        asset_id: restored_aid,
        ..
    } = res_m1
    else {
        panic!("expected Restored, got {res_m1:?}");
    };
    assert_eq!(restored_aid, Some(aid_target));
    let db_aid: Option<i64> = db
        .conn
        .query_row("SELECT asset_id FROM files WHERE id = ?1", params![restored_fid], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(db_aid, Some(aid_target));
    let hist_m1 = db.get_retention_history(ev_m1).unwrap().unwrap();
    assert_eq!(hist_m1.source_asset, Some(aid_m1), "history snapshot stays immutable");
}

#[test]
fn d9_3_entity_observation_distinguishes_unobserved_offline_wrong_volume_missing_corrupted_and_dup()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let hot_stashed = dir.path().join("hot_stashed");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let (fid1, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/obs1.jpg", b"12345678", None);
    let (fid2, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/obs2.jpg", b"abcdefgh", None);

    let ev1 = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-obs1",
            host_id: "pc-1",
            file_id: fid1,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/obs1.jpg",
            reason: "obs test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // 1. Unobserved initial state
    assert_eq!(
        db.check_retained_observation_cached(ev1).unwrap(),
        RetentionEntityStatus::Unobserved
    );

    // 2. Duplicate held_path on same storage MUST be rejected!
    let err_dup = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-dup",
            host_id: "pc-1",
            file_id: fid2,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".trash/obs1.jpg",
            reason: "dup held path",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(
        err_dup.contains("reserved by active retained")
            || err_dup.contains("collides with active retained")
            || err_dup.contains("already exists"),
        "got: {err_dup}"
    );

    // 3. Offline: move hot_root away -> Offline (NEVER missing!), restore & delete abort!
    fs::rename(&hot_root, &hot_stashed).unwrap();
    let rep_off = db
        .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
        .unwrap();
    assert!(matches!(rep_off.status, RetentionEntityStatus::Offline { .. }));
    assert_eq!(rep_off.recorded_observation, RetentionObservation::Unknown);
    assert!(matches!(
        db.restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-off",
            host_id: "pc-1",
            event_id: ev1,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap(),
        RestoreRetainedOutcome::EntityUnusable {
            status: RetentionEntityStatus::Offline { .. },
            ..
        }
    ));
    assert!(matches!(
        db.permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-off",
            host_id: "pc-1",
            event_id: ev1,
            allow_last_copy: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap(),
        DeleteRetainedOutcome::EntityUnusable {
            status: RetentionEntityStatus::Offline { .. },
            ..
        }
    ));
    fs::rename(&hot_stashed, &hot_root).unwrap();

    // 4. Wrong volume -> WrongVolume (NEVER missing/corrupted!), restore & delete abort!
    write_marker(&hot_root, "vol-wrong-999");
    let rep_wv = db
        .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
        .unwrap();
    assert!(matches!(rep_wv.status, RetentionEntityStatus::WrongVolume { .. }));
    assert_eq!(rep_wv.recorded_observation, RetentionObservation::Unknown);
    assert!(matches!(
        db.restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-wv",
            host_id: "pc-1",
            event_id: ev1,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap(),
        RestoreRetainedOutcome::EntityUnusable {
            status: RetentionEntityStatus::WrongVolume { .. },
            ..
        }
    ));
    write_marker(&hot_root, "vol-hot-1");

    // 5. Same-size different-hash -> ContentMismatch (`corrupted`), restore & delete abort!
    fs::write(hot_root.join(".trash/obs1.jpg"), b"87654321").unwrap();
    let rep_corrupt = db
        .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
        .unwrap();
    assert!(matches!(
        rep_corrupt.status,
        RetentionEntityStatus::ContentMismatch {
            expected_size: 8,
            actual_size: 8,
            ..
        }
    ));
    assert_eq!(rep_corrupt.recorded_observation, RetentionObservation::Corrupted);
    assert!(matches!(
        db.permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-corrupt",
            host_id: "pc-1",
            event_id: ev1,
            allow_last_copy: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap(),
        DeleteRetainedOutcome::EntityUnusable {
            status: RetentionEntityStatus::ContentMismatch { .. },
            ..
        }
    ));

    // 6. Missing on verified storage -> MissingOnVerifiedStorage (`missing`), restore & delete abort!
    fs::remove_file(hot_root.join(".trash/obs1.jpg")).unwrap();
    let rep_miss = db
        .observe_retained_entity(ev1, "pc-1", IdentityRequirement::RequireVerified, true, false)
        .unwrap();
    assert_eq!(rep_miss.status, RetentionEntityStatus::MissingOnVerifiedStorage);
    assert_eq!(rep_miss.recorded_observation, RetentionObservation::Missing);
    assert!(matches!(
        db.restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-miss",
            host_id: "pc-1",
            event_id: ev1,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap(),
        RestoreRetainedOutcome::EntityUnusable {
            status: RetentionEntityStatus::MissingOnVerifiedStorage,
            ..
        }
    ));
}

#[test]
fn d9_4_restore_conflicts_require_explicit_choice_cancel_alternate_and_post_choice_race() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    let sk_hot = seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let payload = b"conflict-test-payload";
    let (fid, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/Conf.jpg", payload, None);
    let ev = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-conf",
            host_id: "pc-1",
            file_id: fid,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/Conf.jpg",
            reason: "test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    let orig_dst = hot_root.join("2026/Conf.jpg");
    let held_full = hot_root.join(".trash/Conf.jpg");

    // 1. Same content distinct file -> Conflict (never auto-overwrite!)
    fs::write(&orig_dst, payload).unwrap();
    let c1 = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "c1",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        c1,
        RestoreRetainedOutcome::Conflict { ref reasons, .. }
            if reasons.contains(&RestoreConflictReason::DiskSameContentDistinctFile)
    ));

    // 2. Differing content -> Conflict (both preserved!)
    fs::write(&orig_dst, b"other-bytes-999").unwrap();
    let c2 = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "c2",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        c2,
        RestoreRetainedOutcome::Conflict { ref reasons, .. }
            if reasons.iter().any(|r| matches!(r, RestoreConflictReason::DiskDifferingContent { .. }))
    ));
    assert_eq!(fs::read(&orig_dst).unwrap(), b"other-bytes-999");

    // 3. Hard link to held entity -> SamePhysicalFileAsHeld
    fs::remove_file(&orig_dst).unwrap();
    fs::hard_link(&held_full, &orig_dst).unwrap();
    let c3 = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "c3",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        c3,
        RestoreRetainedOutcome::Conflict { ref reasons, .. }
            if reasons.contains(&RestoreConflictReason::SamePhysicalFileAsHeld)
    ));
    fs::remove_file(&orig_dst).unwrap();

    // 4. Case-insensitive collision in catalog (alternate target `2026/conf.jpg` vs `2026/Conf.jpg`)
    let c4 = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "c4",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id: "hot_1".into(),
                dst_rel_path: "2026/conf.jpg".into(),
            },
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        c4,
        RestoreRetainedOutcome::Conflict { ref reasons, .. }
            if reasons.iter().any(|r| matches!(r, RestoreConflictReason::CaseInsensitivePathCollision { .. }))
    ));

    // 5. DB row only (no file on disk, different content_id at alternate path)
    db.conn
        .execute(
            "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', 'db_only_other_hash', 5, 'image', 'jpg', 1000)",
            [],
        )
        .unwrap();
    let other_cid = db.conn.last_insert_rowid();
    db.conn
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, '2026/dbonly.jpg', 'dbonly.jpg', 'dbonly', '.jpg', 5, 1000, ?2, 'original', 'missing', 1000, 1000)",
            params![sk_hot, other_cid],
        )
        .unwrap();
    let c5 = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "c5",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id: "hot_1".into(),
                dst_rel_path: "2026/dbonly.jpg".into(),
            },
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        c5,
        RestoreRetainedOutcome::Conflict { ref reasons, .. }
            if reasons.iter().any(|r| matches!(r, RestoreConflictReason::CatalogRowOnly { .. }))
    ));

    // 6. Explicit Cancel -> Cancelled, both sides untouched
    assert_eq!(
        db.restore_retained(&RestoreRetainedRequest {
            op_group_id: "cancel",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::Cancel,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap(),
        RestoreRetainedOutcome::Cancelled { event_id: ev }
    );

    // 7. Post-choice race: another process creates the chosen alternate destination right before publish!
    let race_hook = |_tmp: &Path, dst_path: &Path| {
        fs::write(dst_path, b"raced-competitor-file").unwrap();
    };
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "race-alt",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/Conf_alt.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_verify_before_publish: Some(&race_hook),
                ..Default::default()
            },
        )
        .is_err());
    // Both competitor and held entity MUST be preserved, event still active!
    assert_eq!(fs::read(hot_root.join("2026/Conf_alt.jpg")).unwrap(), b"raced-competitor-file");
    assert_eq!(fs::read(&held_full).unwrap(), payload);
    assert!(db.get_active_retention(ev).unwrap().is_some());

    // 8. Clean alternate path succeeds!
    let ok_alt = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "ok-alt",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id: "hot_1".into(),
                dst_rel_path: "2026/Conf_restored.jpg".into(),
            },
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(ok_alt, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
    assert_eq!(fs::read(hot_root.join("2026/Conf_restored.jpg")).unwrap(), payload);
    assert_eq!(fs::read(hot_root.join("2026/Conf_alt.jpg")).unwrap(), b"raced-competitor-file");
    assert!(!held_full.exists());
}

#[test]
fn d9_5_operation_boundaries_reject_outside_root_junction_and_mid_op_mount_perm_content_changes()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let hot_moved = dir.path().join("hot_moved");
    let outside_dir = dir.path().join("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = dir.path().join("outside.jpg");
    fs::write(&outside_file, b"outside-do-not-touch").unwrap();

    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let payload = b"boundary-test-payload";
    let (fid, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/b.jpg", payload, None);
    let ev = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-b",
            host_id: "pc-1",
            file_id: fid,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".quarantine/b.jpg",
            reason: "boundary",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // (a) Outside-root `../outside.jpg` rejected in RestoreToAlternate.
    assert!(db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-esc",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id: "hot_1".into(),
                dst_rel_path: "../outside.jpg".into(),
            },
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert_eq!(fs::read(&outside_file).unwrap(), b"outside-do-not-touch");

    // (b) NTFS junction / Unix symlink inside root rejected before mkdir/write!
    let junc = hot_root.join("escape_link");
    #[cfg(windows)]
    {
        let st = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junc.to_str().unwrap(),
                outside_dir.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(st.success());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside_dir, &junc).unwrap();
    }
    assert!(db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-junc",
            host_id: "pc-1",
            event_id: ev,
            conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id: "hot_1".into(),
                dst_rel_path: "escape_link/sub/b.jpg".into(),
            },
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(!outside_dir.join("sub").exists());

    // (c) Mid-op mount root change in after_planned -> aborts without touching old root!
    let hot_root_c = hot_root.clone();
    let hot_moved_c = hot_moved.clone();
    let mount_change_hook = |_h: &Path, _d: &Path| {
        fs::rename(&hot_root_c, &hot_moved_c).unwrap();
        db.upsert_storage_mount("hot_1", "pc-1", &hot_moved_c).unwrap();
    };
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "rest-mount-chg",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2027/newdir/b.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_planned: Some(&mount_change_hook),
                ..Default::default()
            },
        )
        .is_err());
    assert!(!hot_root.exists(), "old mount root MUST NOT be touched");
    fs::rename(&hot_moved, &hot_root).unwrap();
    db.upsert_storage_mount("hot_1", "pc-1", &hot_root).unwrap();

    // (d) Write permission changed to read_only right before removing held file -> aborts & preserves held!
    let set_readonly_hook = |_h: &Path, _d: &Path| {
        db.conn
            .execute(
                "UPDATE storage_config SET access_mode = 'read_only' WHERE id = 'hot_1'",
                [],
            )
            .unwrap();
    };
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "rest-ro-chg",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/b_ro.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_verified_before_remove_src: Some(&set_readonly_hook),
                ..Default::default()
            },
        )
        .is_err());
    assert_eq!(fs::read(hot_root.join(".quarantine/b.jpg")).unwrap(), payload);
    assert!(db.get_active_retention(ev).unwrap().is_some());

    // Restore write permission and test content tampering right before removing held file.
    db.conn
        .execute(
            "UPDATE storage_config SET access_mode = 'managed' WHERE id = 'hot_1'",
            [],
        )
        .unwrap();
    let tamper_dst_hook = |_h: &Path, d_root: &Path| {
        fs::write(d_root.join("2026/b_tamper.jpg"), b"tampered-dst").unwrap();
    };
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "rest-tamper",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/b_tamper.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_verified_before_remove_src: Some(&tamper_dst_hook),
                ..Default::default()
            },
        )
        .is_err());
    assert_eq!(fs::read(hot_root.join(".quarantine/b.jpg")).unwrap(), payload);
    assert!(db.get_active_retention(ev).unwrap().is_some());
}

#[test]
fn d9_6_interruptions_preserve_last_copy_and_success_recomputes_asset_chosen_and_stats() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let payload = b"last-copy-precious-photo";
    let (fid, cid, aid, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/last.jpg", payload, Some("EOS R6"));
    let ev = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-last",
            host_id: "pc-1",
            file_id: fid,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/last.jpg",
            reason: "test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // Last-copy guard: allow_last_copy=false MUST refuse permanent delete!
    assert!(db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-last-guard",
            host_id: "pc-1",
            event_id: ev,
            allow_last_copy: false,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);

    // 1. Interrupt during copy (forced None OS identity): no panic, held preserved, failed/pending 0.
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "int-copy",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                force_tmp_identity_none: true,
                ..Default::default()
            },
        )
        .is_err());
    assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);
    assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
    assert_eq!(db.count_pending_journal().unwrap(), 0);

    // 2. Interrupt after publish before verified (corrupt published dst): held preserved, not restored!
    let corrupt_pub = |_held: &Path, dst: &Path| {
        fs::write(dst, b"corrupted-after-publish").unwrap();
    };
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "int-pub",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/last_pubfail.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_publish_before_verified: Some(&corrupt_pub),
                ..Default::default()
            },
        )
        .is_err());
    assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);
    assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
    assert_eq!(db.count_pending_journal().unwrap(), 0);

    // 3. Interrupt right before removing held (concurrently fail journal): held preserved!
    let fail_j = |_h: &Path, _d: &Path| {
        let pids = db.verify_journal_pending_consistency().unwrap().pending_ids;
        db.update_journal_state(pids[0], JournalState::Failed, None, Some("conc fail"))
            .unwrap();
    };
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "int-pre-rm",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                    dst_storage_id: "hot_1".into(),
                    dst_rel_path: "2026/last_prerm.jpg".into(),
                },
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_verified_before_remove_src: Some(&fail_j),
                ..Default::default()
            },
        )
        .is_err());
    assert_eq!(fs::read(hot_root.join(".trash/last.jpg")).unwrap(), payload);
    assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
    assert_eq!(db.count_pending_journal().unwrap(), 0);

    // 4. Interrupt AFTER removing held, BEFORE DB commit -> dst file intact, NOT marked restored,
    //    `retained` still present, journal stays `verified` + `journal_pending` = 1 for #72 D10b!
    let trig_fired = Cell::new(false);
    let inject_db_fail = |_h: &Path, _d: &Path| {
        if !trig_fired.get() {
            trig_fired.set(true);
            db.conn
                .execute_batch(
                    "CREATE TRIGGER fail_ret_close BEFORE UPDATE ON retention_history
                         WHEN NEW.outcome = 'restored' BEGIN
                             SELECT RAISE(ABORT, 'injected db commit failure');
                         END;",
                )
                .unwrap();
        }
    };
    assert!(db
        .restore_retained_inner(
            &RestoreRetainedRequest {
                op_group_id: "int-post-rm",
                host_id: "pc-1",
                event_id: ev,
                conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_remove_src_before_db_commit: Some(&inject_db_fail),
                ..Default::default()
            },
        )
        .is_err());
    db.conn
        .execute_batch("DROP TRIGGER IF EXISTS fail_ret_close;")
        .unwrap();
    // Restored destination has the verified copy (last copy NEVER lost!), history NOT closed,
    // `retained` row remains, and journal is `verified` with 1 live `journal_pending` row for #72!
    assert_eq!(fs::read(hot_root.join("2026/last.jpg")).unwrap(), payload);
    assert!(db.get_retention_history(ev).unwrap().unwrap().outcome.is_none());
    assert!(db.get_active_retention(ev).unwrap().is_some());
    assert_eq!(db.count_pending_journal().unwrap(), 1);
    let cons = db.verify_journal_pending_consistency().unwrap();
    assert!(cons.is_consistent());
    let pending_j = db.get_journal_entry(cons.pending_ids[0]).unwrap().unwrap();
    assert_eq!(pending_j.state, "verified");

    // 5. Clean success on a fresh file: verify asset membership, `chosen`, and catalog_generation!
    let (fid_ok, cid_ok, aid_ok, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/clean.jpg", b"clean-restore-ok", Some("EOS R5"));
    let ev_ok = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-clean",
            host_id: "pc-1",
            file_id: fid_ok,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/clean.jpg",
            reason: "clean",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    let gen_before = db.catalog_generation().unwrap();
    let ok = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-clean",
            host_id: "pc-1",
            event_id: ev_ok,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        ok,
        RestoreRetainedOutcome::Restored {
            restored_file_id: Some(f),
            asset_id: Some(a),
            ..
        } if f == fid_ok && a == aid_ok
    ));
    assert!(db.catalog_generation().unwrap() > gen_before);
    let chosen_cid: Option<i64> = db
        .conn
        .query_row(
            "SELECT content_id FROM chosen WHERE asset_id = ?1",
            params![aid_ok],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(chosen_cid, Some(cid_ok));
    let _ = (cid, aid);
}

#[test]
fn review_p0_1_delete_requires_live_independent_healthy_copy_in_dry_run_and_real() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let warm_root = dir.path().join("warm");
    let warm_stashed = dir.path().join("warm_stashed");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage(
        &db,
        "pc-1",
        "warm_1",
        &warm_root,
        StorageTier::Warm,
        AccessMode::Managed,
        BackupMode::None,
        "vol-warm-1",
    );

    let payload = b"12345678";
    let (fid_a, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
    let (_, _, _, _) =
        seed_file(&db, "warm_1", &warm_root, "2026/b.jpg", payload, None);

    let ev_a = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-a",
            host_id: "pc-1",
            file_id: fid_a,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/a.jpg",
            reason: "test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // (a) B is missing on disk while DB row stays `present` -> MUST refuse in both dry_run & real!
    fs::remove_file(warm_root.join("2026/b.jpg")).unwrap();
    for dry in [true, false] {
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-b-missing",
                host_id: "pc-1",
                event_id: ev_a,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .is_err());
    }
    assert_eq!(fs::read(hot_root.join(".trash/a.jpg")).unwrap(), payload);

    // (b) B has same size but different content -> MUST refuse in both dry_run & real!
    fs::write(warm_root.join("2026/b.jpg"), b"87654321").unwrap();
    for dry in [true, false] {
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-b-corrupt",
                host_id: "pc-1",
                event_id: ev_a,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .is_err());
    }
    assert_eq!(fs::read(hot_root.join(".trash/a.jpg")).unwrap(), payload);

    // (c) Hard link to held entity A registered as a normal file -> NOT an independent copy!
    fs::remove_file(warm_root.join("2026/b.jpg")).unwrap();
    let hl_path = hot_root.join("2026/a_hardlink.jpg");
    fs::hard_link(hot_root.join(".trash/a.jpg"), &hl_path).unwrap();
    let (hl_sz, hl_hash) = hash_file_with_algo(&hl_path, HashAlgorithm::Blake3).unwrap();
    let run_hl = db.start_scan_run("hot_1", "incremental").unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "hot_1".into(),
            rel_path: "2026/a_hardlink.jpg".into(),
            file_name: "a_hardlink.jpg".into(),
            file_stem: "a_hardlink".into(),
            ext: ".jpg".into(),
            byte_size: hl_sz,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hl_hash,
            partial_hash: None,
            media_kind: MediaKind::Image,
            format: "jpg".into(),
            role: FileRole::Original,
            metadata: None,
        }],
        run_hl,
    )
    .unwrap();
    for dry in [true, false] {
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-self-alias",
                host_id: "pc-1",
                event_id: ev_a,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .is_err());
    }
    assert_eq!(fs::read(hot_root.join(".trash/a.jpg")).unwrap(), payload);
    fs::remove_file(&hl_path).unwrap();

    // (d) B is healthy on warm_1, but warm_1 is offline -> MUST refuse (Fail Closed)!
    fs::write(warm_root.join("2026/b.jpg"), payload).unwrap();
    fs::rename(&warm_root, &warm_stashed).unwrap();
    for dry in [true, false] {
        assert!(db
            .permanently_delete_retained(&DeleteRetainedRequest {
                op_group_id: "del-warm-offline",
                host_id: "pc-1",
                event_id: ev_a,
                allow_last_copy: false,
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .is_err());
    }
    fs::rename(&warm_stashed, &warm_root).unwrap();

    // (e) B is online, verified, independent, and hash-matched -> dry_run & real succeed!
    let dry_ok = db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-ok-dry",
            host_id: "pc-1",
            event_id: ev_a,
            allow_last_copy: false,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: true,
        })
        .unwrap();
    assert!(matches!(dry_ok, DeleteRetainedOutcome::Deleted { dry_run: true, .. }));
    assert!(hot_root.join(".trash/a.jpg").exists());

    let real_ok = db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-ok-real",
            host_id: "pc-1",
            event_id: ev_a,
            allow_last_copy: false,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(real_ok, DeleteRetainedOutcome::Deleted { dry_run: false, .. }));
    assert!(!hot_root.join(".trash/a.jpg").exists());
    assert_eq!(fs::read(warm_root.join("2026/b.jpg")).unwrap(), payload);
}

#[test]
fn review_p0_2_quarantine_to_trash_aborts_if_source_tampered_before_removal() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let (fid, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/qsrc.jpg", b"original", None);
    let q_ev = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-qsrc",
            host_id: "pc-1",
            file_id: fid,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".quarantine/qsrc.jpg",
            reason: "dup",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // Replace 8-byte "original" with same-length "modified" right before removing quarantine source!
    let tamper_old_q = |old_held: &Path, _new_held: &Path| {
        fs::write(old_held, b"modified").unwrap();
    };
    let err = db
        .move_quarantine_to_trash_inner(
            &QuarantineToTrashRequest {
                op_group_id: "q2t-tamper",
                host_id: "pc-1",
                quarantine_event_id: q_ev,
                new_trash_held_rel_path: ".trash/qsrc.jpg",
                reason: "move to trash",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: false,
            },
            &RetentionTestHooks {
                after_verified_before_remove_src: Some(&tamper_old_q),
                ..Default::default()
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("changed externally"), "got: {err}");

    // Modified quarantine file MUST be preserved, quarantine NOT closed, no trash allocated, 0 committed!
    assert_eq!(fs::read(hot_root.join(".quarantine/qsrc.jpg")).unwrap(), b"modified");
    assert!(db.get_retention_history(q_ev).unwrap().unwrap().outcome.is_none());
    assert!(db.get_active_retention(q_ev).unwrap().is_some());
    assert!(db.list_active_retentions(Some(RetentionKind::Trash)).unwrap().is_empty());
    let committed: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM journal_history WHERE op_group_id = 'q2t-tamper' AND state = 'committed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(committed, 0);
}

#[test]
fn review_p1_3_files_and_retained_never_double_allocate_same_path() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let payload = b"shared-payload-ab";
    let (fid_a, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
    let (fid_b, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/b.jpg", payload, None);
    let (fid_c, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/c.jpg", b"other-c", None);

    let ev_a = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-a",
            host_id: "pc-1",
            file_id: fid_a,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/a.jpg",
            reason: "a",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    let ev_b = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-b",
            host_id: "pc-1",
            file_id: fid_b,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/b.jpg",
            reason: "b",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // Delete physical held file of B only, then try to restore A into B's reserved held_path!
    fs::remove_file(hot_root.join(".trash/b.jpg")).unwrap();
    let conf = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-a-into-b",
            host_id: "pc-1",
            event_id: ev_a,
            conflict_choice: RestoreConflictChoice::RestoreToAlternate {
                dst_storage_id: "hot_1".into(),
                dst_rel_path: ".trash/b.jpg".into(),
            },
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        conf,
        RestoreRetainedOutcome::Conflict { ref reasons, .. }
            if reasons.iter().any(|r| matches!(r, RestoreConflictReason::RetainedPathReserved { event_id, .. } if *event_id == ev_b))
    ));

    // Conversely, try to put C into `2026/a.jpg` where only a missing `files` placeholder exists -> MUST refuse!
    let err_put = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-c-into-files-row",
            host_id: "pc-1",
            file_id: fid_c,
            kind: RetentionKind::Trash,
            held_rel_path: "2026/a.jpg",
            reason: "collide with files row",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_put.contains("collides with catalog file"), "got: {err_put}");
}

#[test]
fn review_p1_4_quarantine_to_trash_then_restore_to_original_location_works_and_protects_reused_rows()
{
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    // (a) Normal roundtrip: Quarantine -> Trash -> RequireExplicitChoice restore to original location!
    let (fid1, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/rt.jpg", b"roundtrip-payload", None);
    let q1 = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "rt-q",
            host_id: "pc-1",
            file_id: fid1,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".quarantine/rt.jpg",
            reason: "dup",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    let t1 = db
        .move_quarantine_to_trash(&QuarantineToTrashRequest {
            op_group_id: "rt-q2t",
            host_id: "pc-1",
            quarantine_event_id: q1,
            new_trash_held_rel_path: ".trash/rt.jpg",
            reason: "to trash",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .new_trash_event_id
        .unwrap();
    let role_mid: String = db
        .conn
        .query_row("SELECT role FROM files WHERE id = ?1", params![fid1], |r| r.get(0))
        .unwrap();
    assert_eq!(role_mid, "trashed");

    let restored = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rt-rest",
            host_id: "pc-1",
            event_id: t1,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(
        restored,
        RestoreRetainedOutcome::Restored {
            restored_file_id: Some(f),
            ref restore_role,
            ..
        } if f == fid1 && restore_role == "original"
    ));
    let (final_role, final_pres): (String, String) = db
        .conn
        .query_row(
            "SELECT role, presence FROM files WHERE id = ?1",
            params![fid1],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(final_role, "original");
    assert_eq!(final_pres, "present");

    // (b) Reused original path: Quarantine -> new live file at original path -> Quarantine -> Trash
    //     MUST NOT modify the new live file's role!
    let (fid2, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/reused2.jpg", b"old-2", None);
    let q2 = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "ru-q",
            host_id: "pc-1",
            file_id: fid2,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".quarantine/reused2.jpg",
            reason: "dup",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    let (live_fid2, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/reused2.jpg", b"brand-new-2", None);
    db.move_quarantine_to_trash(&QuarantineToTrashRequest {
        op_group_id: "ru-q2t",
        host_id: "pc-1",
        quarantine_event_id: q2,
        new_trash_held_rel_path: ".trash/reused2.jpg",
        reason: "to trash",
        expires_ns: None,
        min_free_bytes: 0,
        available_bytes_override: Some(1_000_000),
        identity_req: IdentityRequirement::RequireVerified,
        dry_run: false,
    })
    .unwrap();
    let (live_role, live_pres): (String, String) = db
        .conn
        .query_row(
            "SELECT role, presence FROM files WHERE id = ?1",
            params![live_fid2],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(live_role, "original");
    assert_eq!(live_pres, "present");
}

#[test]
fn review_p1_5_delete_verified_failure_marks_failed_and_pending_blocks_redelete() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let warm_root = dir.path().join("warm");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage(
        &db,
        "pc-1",
        "warm_1",
        &warm_root,
        StorageTier::Warm,
        AccessMode::Managed,
        BackupMode::None,
        "vol-warm-1",
    );

    let payload = b"delete-verified-fail-test";
    let (fid_a, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/dvf.jpg", payload, None);
    let (_, _, _, _) =
        seed_file(&db, "warm_1", &warm_root, "2026/dvf.jpg", payload, None);
    let ev = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-dvf",
            host_id: "pc-1",
            file_id: fid_a,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/dvf.jpg",
            reason: "test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // (a) Reject ONLY `verified` update on journal_history -> fails cleanly, transitions to `failed`, pending == 0!
    db.conn
        .execute_batch(
            "CREATE TRIGGER fail_del_verified BEFORE UPDATE ON journal_history
                 WHEN NEW.state = 'verified' BEGIN
                     SELECT RAISE(ABORT, 'injected verified failure');
                 END;",
        )
        .unwrap();
    assert!(db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-ver-fail",
            host_id: "pc-1",
            event_id: ev,
            allow_last_copy: false,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    db.conn
        .execute_batch("DROP TRIGGER fail_del_verified;")
        .unwrap();
    assert_eq!(fs::read(hot_root.join(".trash/dvf.jpg")).unwrap(), payload);
    assert_eq!(db.count_pending_journal().unwrap(), 0, "failed pre-removal MUST clear pending");

    // (b) If an incomplete pending operation exists for the same target, new deletion MUST be refused!
    let stray_jid = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "stray-pending".into(),
            op_type: JournalOpType::TrashDelete,
            state: JournalState::Planned,
            host_id: Some("pc-1".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("hot_1".into()),
            src_rel_path: Some(".trash/dvf.jpg".into()),
            dst_storage_id: Some("hot_1".into()),
            dst_rel_path: Some(".trash/dvf.jpg".into()),
            expected_algo: Some("blake3".into()),
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        })
        .unwrap();
    let err_pending = db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-blocked-by-pending",
            host_id: "pc-1",
            event_id: ev,
            allow_last_copy: false,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_pending.contains("still pending"), "got: {err_pending}");
    db.update_journal_state(stray_jid, JournalState::Failed, None, Some("cleaned"))
        .unwrap();

    // Retry now succeeds cleanly with 0 pending!
    let ok = db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-retry-ok",
            host_id: "pc-1",
            event_id: ev,
            allow_last_copy: false,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(ok, DeleteRetainedOutcome::Deleted { dry_run: false, .. }));
    assert_eq!(db.count_pending_journal().unwrap(), 0);
}

#[test]
fn review_p2_6_observe_retained_entity_all_four_flag_combinations() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let (fid, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/obs4.jpg", b"obs-4-combos", None);
    let ev = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-obs4",
            host_id: "pc-1",
            file_id: fid,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/obs4.jpg",
            reason: "obs",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // All 3 non-persisting combinations MUST produce ZERO SQLite total_changes!
    for (persist, dry_run) in [(false, false), (false, true), (true, true)] {
        let before = db.conn.total_changes();
        let rep = db
            .observe_retained_entity(
                ev,
                "pc-1",
                IdentityRequirement::RequireVerified,
                persist,
                dry_run,
            )
            .unwrap();
        assert!(matches!(rep.status, RetentionEntityStatus::VerifiedPresent { .. }));
        assert_eq!(rep.recorded_observation, RetentionObservation::Unknown);
        assert_eq!(
            db.conn.total_changes(),
            before,
            "persist={persist}, dry_run={dry_run} MUST perform ZERO DB writes"
        );
    }

    // Only (persist=true, dry_run=false) writes observation = 'present'!
    let rep_persist = db
        .observe_retained_entity(ev, "pc-1", IdentityRequirement::RequireVerified, true, false)
        .unwrap();
    assert_eq!(rep_persist.recorded_observation, RetentionObservation::Present);
}

#[test]
fn review_p1_7_post_removal_db_commit_failure_across_all_four_operations_for_d10b() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );

    let install_commit_block = |db: &Database| {
        db.conn
            .execute_batch(
                "CREATE TRIGGER fail_committed_only BEFORE UPDATE ON journal_history
                     WHEN NEW.state = 'committed' BEGIN
                         SELECT RAISE(ABORT, 'injected committed failure');
                     END;",
            )
            .unwrap();
    };
    let drop_commit_block = |db: &Database| {
        db.conn
            .execute_batch("DROP TRIGGER IF EXISTS fail_committed_only;")
            .unwrap();
    };

    // 1. New retention (put_to_retention): src gone, held exists, no new history/retained,
    //    journal verified + pending=1 with `d9_recovery=` containing reason/expires_ns!
    let (fid1, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/op1.jpg", b"op1-bytes", None);
    install_commit_block(&db);
    assert!(db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "p7-put",
            host_id: "pc-1",
            file_id: fid1,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/op1.jpg",
            reason: "keep-this-reason",
            expires_ns: Some(9_999_999),
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    drop_commit_block(&db);
    assert!(!hot_root.join("2026/op1.jpg").exists());
    assert_eq!(fs::read(hot_root.join(".trash/op1.jpg")).unwrap(), b"op1-bytes");
    assert!(db.list_active_retentions(None).unwrap().is_empty());
    let p1 = db.verify_journal_pending_consistency().unwrap().pending_ids;
    assert_eq!(p1.len(), 1);
    let j1 = db.get_journal_entry(p1[0]).unwrap().unwrap();
    assert_eq!(j1.state, "verified");
    let msg1 = j1.error_message.as_deref().unwrap_or("");
    assert!(msg1.contains("d9_recovery=") && msg1.contains("keep-this-reason") && msg1.contains("9999999"));
    db.update_journal_state(p1[0], JournalState::Failed, None, Some("reset")).unwrap();

    // 2. Quarantine -> Trash: old quarantine gone, new trash exists, old quarantine still active, no new trash row!
    let (fid2, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/op2.jpg", b"op2-bytes", None);
    let q2 = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "p7-q2-seed",
            host_id: "pc-1",
            file_id: fid2,
            kind: RetentionKind::Quarantine,
            held_rel_path: ".quarantine/op2.jpg",
            reason: "q2",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    install_commit_block(&db);
    assert!(db
        .move_quarantine_to_trash(&QuarantineToTrashRequest {
            op_group_id: "p7-q2t",
            host_id: "pc-1",
            quarantine_event_id: q2,
            new_trash_held_rel_path: ".trash/op2.jpg",
            reason: "q2t-reason",
            expires_ns: Some(8_888_888),
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    drop_commit_block(&db);
    assert!(!hot_root.join(".quarantine/op2.jpg").exists());
    assert_eq!(fs::read(hot_root.join(".trash/op2.jpg")).unwrap(), b"op2-bytes");
    assert!(db.get_active_retention(q2).unwrap().is_some());
    assert!(db.list_active_retentions(Some(RetentionKind::Trash)).unwrap().is_empty());
    let p2 = db.verify_journal_pending_consistency().unwrap().pending_ids;
    assert_eq!(p2.len(), 1);
    let j2 = db.get_journal_entry(p2[0]).unwrap().unwrap();
    assert_eq!(j2.state, "verified");
    assert!(j2.error_message.as_deref().unwrap_or("").contains("q2t-reason"));
    db.update_journal_state(p2[0], JournalState::Failed, None, Some("reset")).unwrap();

    // 3. Permanent delete: held file gone, no copy destination, old event still active!
    let (fid3, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/op3.jpg", b"op3-bytes", None);
    let t3 = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "p7-t3-seed",
            host_id: "pc-1",
            file_id: fid3,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/op3.jpg",
            reason: "t3",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    install_commit_block(&db);
    assert!(db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "p7-del",
            host_id: "pc-1",
            event_id: t3,
            allow_last_copy: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    drop_commit_block(&db);
    assert!(!hot_root.join(".trash/op3.jpg").exists());
    assert!(db.get_active_retention(t3).unwrap().is_some());
    let p3 = db.verify_journal_pending_consistency().unwrap().pending_ids;
    assert_eq!(p3.len(), 1);
    assert_eq!(db.get_journal_entry(p3[0]).unwrap().unwrap().state, "verified");
    db.update_journal_state(p3[0], JournalState::Failed, None, Some("reset")).unwrap();

    // 4. Restore: held file gone, restored destination intact, old event still active!
    let (fid4, _, _, _) =
        seed_file(&db, "hot_1", &hot_root, "2026/op4.jpg", b"op4-bytes", None);
    let t4 = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "p7-t4-seed",
            host_id: "pc-1",
            file_id: fid4,
            kind: RetentionKind::Trash,
            held_rel_path: ".trash/op4.jpg",
            reason: "t4",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();
    install_commit_block(&db);
    assert!(db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "p7-rest",
            host_id: "pc-1",
            event_id: t4,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    drop_commit_block(&db);
    assert!(!hot_root.join(".trash/op4.jpg").exists());
    assert_eq!(fs::read(hot_root.join("2026/op4.jpg")).unwrap(), b"op4-bytes");
    assert!(db.get_active_retention(t4).unwrap().is_some());
    let p4 = db.verify_journal_pending_consistency().unwrap().pending_ids;
    assert_eq!(p4.len(), 1);
    assert_eq!(db.get_journal_entry(p4[0]).unwrap().unwrap().state, "verified");
}

#[test]
fn rereview_p1_scan_move_backup_ingest_reject_retained_paths_and_shadowed_held_files_protected()
{
    use crate::repo::{BackupFileRequest, MoveFileRequest};

    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let warm_root = dir.path().join("warm");
    let bak_root = dir.path().join("bak");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    let sk_hot = seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage(
        &db,
        "pc-1",
        "warm_1",
        &warm_root,
        StorageTier::Warm,
        AccessMode::Managed,
        BackupMode::None,
        "vol-warm-1",
    );
    seed_storage(
        &db,
        "pc-1",
        "bak_1",
        &bak_root,
        StorageTier::Backup,
        AccessMode::Managed,
        BackupMode::Managed,
        "vol-bak-1",
    );

    let payload = b"retained-reserved-payload";
    let (fid_a, cid_a, _, hash_a) =
        seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
    let (fid_other, _, _, _) =
        seed_file(&db, "warm_1", &warm_root, "2026/other.jpg", payload, None);

    let ev_a = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-a",
            host_id: "pc-1",
            file_id: fid_a,
            kind: RetentionKind::Quarantine,
            held_rel_path: "held/a.jpg",
            reason: "dup",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // 1. Scan (`upsert_scanned_batch`) MUST reject registering reserved `held/a.jpg`!
    let run_scan = db.start_scan_run("hot_1", "incremental").unwrap();
    let err_scan = db
        .upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "hot_1".into(),
                rel_path: "held/a.jpg".into(),
                file_name: "a.jpg".into(),
                file_stem: "a".into(),
                ext: ".jpg".into(),
                byte_size: payload.len() as u64,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash_a.clone(),
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpg".into(),
                role: FileRole::Original,
                metadata: None,
            }],
            run_scan,
        )
        .unwrap_err()
        .to_string();
    assert!(err_scan.contains("reserved by active retained"), "got: {err_scan}");

    // 2. Move of same-content `other.jpg` into reserved `held/a.jpg` (physical held file present)
    //    MUST be rejected (dry_run & real), preserving `other.jpg`!
    for dry in [true, false] {
        let err_mv = db
            .move_file(&MoveFileRequest {
                op_group_id: "mv-into-held-present",
                host_id: "pc-1",
                file_id: fid_other,
                dst_storage_id: "hot_1",
                dst_rel_path: "held/a.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(err_mv.contains("reserved by active retained"), "got: {err_mv}");
    }
    assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);

    // 3. Move of same-content `other.jpg` into reserved `held/a.jpg` when physical held file is
    //    missing MUST ALSO be rejected, preserving `other.jpg`!
    let stashed_held = dir.path().join("stashed_held_a.jpg");
    fs::rename(hot_root.join("held/a.jpg"), &stashed_held).unwrap();
    let err_mv_missing = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-into-held-missing",
            host_id: "pc-1",
            file_id: fid_other,
            dst_storage_id: "hot_1",
            dst_rel_path: "held/a.jpg",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(
        err_mv_missing.contains("reserved by active retained"),
        "got: {err_mv_missing}"
    );
    assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);
    fs::rename(&stashed_held, hot_root.join("held/a.jpg")).unwrap();

    // 4. Backup into a path reserved by `retained` on backup storage MUST be rejected too!
    let sk_bak = require_storage_key(&db.conn, "bak_1").unwrap();
    db.conn
        .execute(
            "INSERT INTO retention_history (
                    kind, legacy_id, source_file, source_asset, source_content,
                    storage, original_path, original_role, held_path,
                    hash_algo, hash_hex, bytes, reason, last_copy,
                    entered, expires, restored, deleted, outcome
                 ) VALUES ('trash', 99, NULL, NULL, ?1, 'bak_1', '2026/x.jpg', 'original', 'held/bak_res.jpg',
                           'blake3', ?2, ?3, 'test', 0, 1000, NULL, NULL, NULL, NULL)",
            params![cid_a, hash_a, payload.len() as i64],
        )
        .unwrap();
    let bak_ev = db.conn.last_insert_rowid();
    db.conn
        .execute(
            "INSERT INTO retained (event_id, storage_key, held_path, asset_id, content_id, restore_role, observation)
                 VALUES (?1, ?2, 'held/bak_res.jpg', NULL, ?3, 'original', 'unknown')",
            params![bak_ev, sk_bak, cid_a],
        )
        .unwrap();
    let err_bak = db
        .backup_file(&BackupFileRequest {
            op_group_id: "bak-into-held",
            host_id: "pc-1",
            file_id: fid_other,
            dst_storage_id: "bak_1",
            dst_rel_path: "held/bak_res.jpg",
            dst_sealed: false,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_bak.contains("reserved by active retained"), "got: {err_bak}");

    // 5. If a catalog ALREADY has a double-registered live `files` row at `held/a.jpg`,
    //    restore, quarantine_to_trash, and permanent delete MUST refuse to silently delete it!
    db.conn
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, 'held/a.jpg', 'a.jpg', 'a', '.jpg', ?2, 1000, ?3, 'original', 'present', 1000, 1000)",
            params![sk_hot, payload.len() as i64, cid_a],
        )
        .unwrap();
    let shadow_fid = db.conn.last_insert_rowid();

    assert!(db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-shadowed",
            host_id: "pc-1",
            event_id: ev_a,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(db
        .move_quarantine_to_trash(&QuarantineToTrashRequest {
            op_group_id: "q2t-shadowed",
            host_id: "pc-1",
            quarantine_event_id: ev_a,
            new_trash_held_rel_path: ".trash/a_new.jpg",
            reason: "shadowed",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert!(db
        .permanently_delete_retained(&DeleteRetainedRequest {
            op_group_id: "del-shadowed",
            host_id: "pc-1",
            event_id: ev_a,
            allow_last_copy: true,
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .is_err());
    assert_eq!(fs::read(hot_root.join("held/a.jpg")).unwrap(), payload);

    // Remove the synthetic shadowed row; restoring ev_a succeeds cleanly with NO phantom present row at held/a.jpg!
    db.conn
        .execute("DELETE FROM files WHERE id = ?1", params![shadow_fid])
        .unwrap();
    let ok = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-clean-after",
            host_id: "pc-1",
            event_id: ev_a,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(ok, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
    let phantom_count: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path = 'held/a.jpg' AND presence = 'present'",
            params![sk_hot],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(phantom_count, 0, "NO phantom present row may remain at held/a.jpg");
}

#[test]
fn rereview2_p1_non_ascii_case_folding_and_double_registered_source_guards() {
    use crate::repo::MoveFileRequest;

    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let warm_root = dir.path().join("warm");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    let sk_hot = seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage(
        &db,
        "pc-1",
        "warm_1",
        &warm_root,
        StorageTier::Warm,
        AccessMode::Managed,
        BackupMode::None,
        "vol-warm-1",
    );

    let payload = b"non-ascii-case-fold-payload";
    let (fid_a, cid_a, _, hash_a) =
        seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
    let (fid_other, _, _, _) =
        seed_file(&db, "warm_1", &warm_root, "2026/other.jpg", payload, None);

    // Retain into non-ASCII uppercase `held/É.jpg`.
    let ev_a = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-nonascii",
            host_id: "pc-1",
            file_id: fid_a,
            kind: RetentionKind::Quarantine,
            held_rel_path: "held/\u{00C9}.jpg",
            reason: "non-ascii test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    // 1a. Scan (`upsert_scanned_batch`) with lowercase `held/é.jpg` MUST be rejected!
    let run_scan = db.start_scan_run("hot_1", "incremental").unwrap();
    let err_scan = db
        .upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "hot_1".into(),
                rel_path: "held/\u{00E9}.jpg".into(),
                file_name: "\u{00E9}.jpg".into(),
                file_stem: "\u{00E9}".into(),
                ext: ".jpg".into(),
                byte_size: payload.len() as u64,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash_a.clone(),
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpg".into(),
                role: FileRole::Original,
                metadata: None,
            }],
            run_scan,
        )
        .unwrap_err()
        .to_string();
    assert!(err_scan.contains("reserved by active retained"), "got: {err_scan}");

    // 1b. Move same-content `other.jpg` into `held/é.jpg` (physical held file present) -> rejected!
    let err_mv1 = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-nonascii-present",
            host_id: "pc-1",
            file_id: fid_other,
            dst_storage_id: "hot_1",
            dst_rel_path: "held/\u{00E9}.jpg",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_mv1.contains("reserved by active retained"), "got: {err_mv1}");
    assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);

    // 1c. Move same-content `other.jpg` into `held/é.jpg` when physical held file is missing -> rejected!
    let stashed = dir.path().join("stashed_nonascii.jpg");
    fs::rename(hot_root.join("held/\u{00C9}.jpg"), &stashed).unwrap();
    let err_mv2 = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-nonascii-missing",
            host_id: "pc-1",
            file_id: fid_other,
            dst_storage_id: "hot_1",
            dst_rel_path: "held/\u{00E9}.jpg",
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_mv2.contains("reserved by active retained"), "got: {err_mv2}");
    assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);
    fs::rename(&stashed, hot_root.join("held/\u{00C9}.jpg")).unwrap();

    // 2. Simulate pre-existing double-registered live `files` row at `held/É.jpg`:
    //    BOTH `move_file` AND `put_to_retention` using that File ID as source MUST be rejected
    //    in BOTH dry_run and real runs, preserving held entity, retention history, and source row!
    db.conn
        .execute(
            "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, content_id, role, presence, created_at, updated_at
                 ) VALUES (?1, 'held/\u{00C9}.jpg', '\u{00C9}.jpg', '\u{00C9}', '.jpg', ?2, 1000, ?3, 'original', 'present', 1000, 1000)",
            params![sk_hot, payload.len() as i64, cid_a],
        )
        .unwrap();
    let dup_src_fid = db.conn.last_insert_rowid();

    for dry in [true, false] {
        let err_mv_src = db
            .move_file(&MoveFileRequest {
                op_group_id: "mv-from-reserved-src",
                host_id: "pc-1",
                file_id: dup_src_fid,
                dst_storage_id: "hot_1",
                dst_rel_path: "2026/normal.jpg",
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(
            err_mv_src.contains("reserved by active retained"),
            "got: {err_mv_src}"
        );

        let err_put_src = db
            .put_to_retention(&PutToRetentionRequest {
                op_group_id: "put-from-reserved-src",
                host_id: "pc-1",
                file_id: dup_src_fid,
                kind: RetentionKind::Trash,
                held_rel_path: ".trash/from_dup.jpg",
                reason: "should fail",
                expires_ns: None,
                min_free_bytes: 0,
                available_bytes_override: Some(1_000_000),
                identity_req: IdentityRequirement::RequireVerified,
                dry_run: dry,
            })
            .unwrap_err()
            .to_string();
        assert!(
            err_put_src.contains("reserved by active retained"),
            "got: {err_put_src}"
        );
    }

    // Held file, retention event, and synthetic source row MUST all remain intact!
    assert_eq!(fs::read(hot_root.join("held/\u{00C9}.jpg")).unwrap(), payload);
    assert!(!hot_root.join("2026/normal.jpg").exists());
    assert!(db.get_active_retention(ev_a).unwrap().is_some());
    let src_pres: String = db
        .conn
        .query_row(
            "SELECT presence FROM files WHERE id = ?1",
            params![dup_src_fid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(src_pres, "present");

    // Remove the synthetic row and confirm clean restore leaves 0 phantom rows.
    db.conn
        .execute("DELETE FROM files WHERE id = ?1", params![dup_src_fid])
        .unwrap();
    let ok = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-nonascii-ok",
            host_id: "pc-1",
            event_id: ev_a,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(ok, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
    let remaining_held: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path LIKE 'held/%' AND presence = 'present'",
            params![sk_hot],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining_held, 0);
}

#[test]
fn rereview3_p1_greek_final_sigma_and_physical_alias_rejected_in_scan_move_restore() {
    use crate::repo::MoveFileRequest;

    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let warm_root = dir.path().join("warm");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "Main PC", "windows").unwrap();
    let sk_hot = seed_storage(
        &db,
        "pc-1",
        "hot_1",
        &hot_root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot-1",
    );
    seed_storage(
        &db,
        "pc-1",
        "warm_1",
        &warm_root,
        StorageTier::Warm,
        AccessMode::Managed,
        BackupMode::None,
        "vol-warm-1",
    );

    // Greek uppercase `ΑΣ/a.jpg` vs lowercase `ασ/a.jpg` (word-final Σ -> ς in str::to_lowercase!)
    let upper_held = "\u{0391}\u{03A3}/a.jpg";
    let lower_held = "\u{03B1}\u{03C3}/a.jpg";
    let final_sigma_held = "\u{03B1}\u{03C2}/a.jpg";
    assert!(rel_paths_case_eq(upper_held, lower_held));
    assert!(rel_paths_case_eq(upper_held, final_sigma_held));

    let payload = b"greek-sigma-payload";
    let (fid_a, _, _, hash_a) =
        seed_file(&db, "hot_1", &hot_root, "2026/a.jpg", payload, None);
    let (fid_other, _, _, _) =
        seed_file(&db, "warm_1", &warm_root, "2026/other.jpg", payload, None);

    let ev_a = db
        .put_to_retention(&PutToRetentionRequest {
            op_group_id: "put-sigma",
            host_id: "pc-1",
            file_id: fid_a,
            kind: RetentionKind::Quarantine,
            held_rel_path: upper_held,
            reason: "sigma test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap();

    #[cfg(windows)]
    assert!(
        hot_root.join(lower_held).exists(),
        "sanity check: Windows treats ΑΣ/a.jpg and ασ/a.jpg as the same path"
    );

    // 1. Scan registration at `ασ/a.jpg` MUST be rejected!
    let run_scan = db.start_scan_run("hot_1", "incremental").unwrap();
    let err_scan = db
        .upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "hot_1".into(),
                rel_path: lower_held.into(),
                file_name: "a.jpg".into(),
                file_stem: "a".into(),
                ext: ".jpg".into(),
                byte_size: payload.len() as u64,
                mtime_ns: 1_700_000_000_000_000_000,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: hash_a,
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpg".into(),
                role: FileRole::Original,
                metadata: None,
            }],
            run_scan,
        )
        .unwrap_err()
        .to_string();
    assert!(err_scan.contains("reserved by active retained"), "got: {err_scan}");

    // 2. Move of same-content `other.jpg` into `ασ/a.jpg` (physical held file present) -> rejected!
    let err_mv1 = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-sigma-present",
            host_id: "pc-1",
            file_id: fid_other,
            dst_storage_id: "hot_1",
            dst_rel_path: lower_held,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_mv1.contains("reserved by active retained"), "got: {err_mv1}");
    assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);

    // 3. Move of same-content `other.jpg` into `ασ/a.jpg` when physical held file is missing -> rejected!
    let stashed = dir.path().join("stashed_sigma.jpg");
    fs::rename(hot_root.join(upper_held), &stashed).unwrap();
    let err_mv2 = db
        .move_file(&MoveFileRequest {
            op_group_id: "mv-sigma-missing",
            host_id: "pc-1",
            file_id: fid_other,
            dst_storage_id: "hot_1",
            dst_rel_path: lower_held,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap_err()
        .to_string();
    assert!(err_mv2.contains("reserved by active retained"), "got: {err_mv2}");
    assert_eq!(fs::read(warm_root.join("2026/other.jpg")).unwrap(), payload);
    fs::rename(&stashed, hot_root.join(upper_held)).unwrap();

    // 4. Restore ev_a -> succeeds cleanly and NO phantom present row remains at `ασ/a.jpg` or `ΑΣ/a.jpg`!
    let ok = db
        .restore_retained(&RestoreRetainedRequest {
            op_group_id: "rest-sigma-ok",
            host_id: "pc-1",
            event_id: ev_a,
            conflict_choice: RestoreConflictChoice::RequireExplicitChoice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap();
    assert!(matches!(ok, RestoreRetainedOutcome::Restored { dry_run: false, .. }));
    assert_eq!(fs::read(hot_root.join("2026/a.jpg")).unwrap(), payload);
    let phantom_count: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM files WHERE storage_key = ?1 AND rel_path != '2026/a.jpg' AND presence = 'present'",
            params![sk_hot],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(phantom_count, 0);
}

#[cfg(windows)]
#[test]
fn issue91_windows_retained_names_present_and_missing() {
    for (held, other, alias) in [
        ("held/Straße.jpg", "held/STRASSE.jpg", false),
        ("held/É.jpg", "held/é.jpg", true),
        ("held/ΑΣ.jpg", "held/ασ.jpg", true),
    ] {
        for missing in [false, true] {
            check_windows_reservation(held, other, alias, missing);
        }
    }
}

#[cfg(windows)]
fn check_windows_reservation(held: &str, other: &str, alias: bool, missing: bool) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("hot");
    let warm = dir.path().join("warm");
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc-1", "PC", "windows").unwrap();
    let sk = seed_storage(
        &db,
        "pc-1",
        "hot",
        &root,
        StorageTier::Hot,
        AccessMode::Managed,
        BackupMode::None,
        "vol-hot",
    );
    seed_storage(
        &db,
        "pc-1",
        "warm",
        &warm,
        StorageTier::Warm,
        AccessMode::Managed,
        BackupMode::None,
        "vol-warm",
    );

    let retain = |src: &str, dst: &str, data: &[u8]| {
        let (fid, _, _, _) = seed_file(&db, "hot", &root, src, data, None);
        db.put_to_retention(&PutToRetentionRequest {
            op_group_id: "put",
            host_id: "pc-1",
            file_id: fid,
            kind: RetentionKind::Quarantine,
            held_rel_path: dst,
            reason: "test",
            expires_ns: None,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run: false,
        })
        .unwrap()
        .event_id
        .unwrap()
    };
    let event = retain("a.jpg", held, b"original");
    let second = retain("b.jpg", "held/b.jpg", b"restore");
    let (fid, _, _, _) = seed_file(&db, "warm", &warm, "move.jpg", b"move", None);
    let path = root.join(held);
    let target = root.join(other);
    let stash = dir.path().join("stash");
    // Probe the filesystem independently of the catalog comparator.
    if target.try_exists().unwrap() {
        assert!(same_file::is_same_file(&path, &target).unwrap());
        assert!(alias);
    } else {
        fs::File::create_new(&target).unwrap();
        assert!(!same_file::is_same_file(&path, &target).unwrap());
        fs::remove_file(&target).unwrap();
    }
    if missing {
        fs::rename(&path, &stash).unwrap();
    }
    let restore = |event_id, conflict_choice, dry_run| {
        db.restore_retained(&RestoreRetainedRequest {
            op_group_id: "restore",
            host_id: "pc-1",
            event_id,
            conflict_choice,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run,
        })
        .unwrap()
    };
    let alternate = || RestoreConflictChoice::RestoreToAlternate {
        dst_storage_id: "hot".into(),
        dst_rel_path: other.into(),
    };
    let move_to = |dry_run| {
        db.move_file(&crate::repo::MoveFileRequest {
            op_group_id: "move",
            host_id: "pc-1",
            file_id: fid,
            dst_storage_id: "hot",
            dst_rel_path: other,
            min_free_bytes: 0,
            available_bytes_override: Some(1_000_000),
            identity_req: IdentityRequirement::RequireVerified,
            dry_run,
        })
    };

    let before = db.conn.total_changes();
    if !alias && !missing {
        // Distinct names must not bypass the physical identity guard.
        fs::hard_link(&path, &target).unwrap();
        let err = move_to(true).unwrap_err().to_string();
        assert!(
            err.contains("same physical file as active retained"),
            "{err}"
        );
        fs::remove_file(&target).unwrap();
    }
    let existed = target.try_exists().unwrap();
    eprintln!("{held} / {other}: missing={missing}, target exists={existed}");
    let planned = move_to(true);
    let restored = restore(second, alternate(), true);
    assert_eq!(db.conn.total_changes(), before);
    assert_eq!(target.try_exists().unwrap(), existed);
    assert_eq!(path.try_exists().unwrap(), !missing);
    assert_eq!(
        fs::read(if missing { &stash } else { &path }).unwrap(),
        b"original"
    );
    assert_eq!(fs::read(root.join("held/b.jpg")).unwrap(), b"restore");
    assert_eq!(fs::read(warm.join("move.jpg")).unwrap(), b"move");

    if alias {
        for result in [planned, move_to(false)] {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("reserved by active retained"));
        }
        for outcome in [restored, restore(second, alternate(), false)] {
            let RestoreRetainedOutcome::Conflict { reasons, .. } = outcome else {
                panic!("expected a reservation conflict for {other}");
            };
            assert!(reasons.iter().any(|r| matches!(
                r,
                RestoreConflictReason::RetainedPathReserved { event_id, .. } if *event_id == event
            )));
        }
    } else {
        assert!(planned.unwrap().dry_run);
        assert!(matches!(
            restored,
            RestoreRetainedOutcome::Restored { dry_run: true, .. }
        ));
        if missing {
            assert!(matches!(
                restore(second, alternate(), false),
                RestoreRetainedOutcome::Restored { dry_run: false, .. }
            ));
        } else {
            move_to(false).unwrap();
            assert!(!same_file::is_same_file(&path, &target).unwrap());
        }
    }

    // Submit a scan record even for a missing alias (e.g. stale scan batch).
    let run = db.start_scan_run("hot", "incremental").unwrap();
    let (file_name, file_stem, ext) = split_rel_path_parts(other);
    let bytes: &[u8] = if alias {
        b"original"
    } else if missing {
        b"restore"
    } else {
        b"move"
    };
    let scan = db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "hot".into(),
            rel_path: other.into(),
            file_name,
            file_stem,
            ext,
            byte_size: bytes.len() as u64,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: blake3::hash(bytes).to_hex().to_string(),
            partial_hash: None,
            media_kind: MediaKind::Image,
            format: "jpg".into(),
            role: FileRole::Original,
            metadata: None,
        }],
        run,
    );
    if alias {
        assert!(scan
            .unwrap_err()
            .to_string()
            .contains("reserved by active retained"));
    } else {
        scan.unwrap();
    }
    if missing {
        fs::rename(&stash, &path).unwrap();
    }
    assert!(matches!(
        restore(event, RestoreConflictChoice::RequireExplicitChoice, false),
        RestoreRetainedOutcome::Restored { dry_run: false, .. }
    ));
    assert_eq!(fs::read(root.join("a.jpg")).unwrap(), b"original");
    assert!(!path.exists());
    let present = |rel: &str| {
        db.conn.query_row(
            "SELECT count(*) FROM files WHERE storage_key=?1 AND rel_path=?2 AND presence='present'",
            params![sk, rel],
            |r| r.get::<_, i64>(0),
        ).unwrap()
    };
    assert_eq!(present(held), 0);
    assert_eq!(present(other), i64::from(!alias));
    if !alias {
        assert_eq!(fs::read(target).unwrap(), bytes);
    }
}
