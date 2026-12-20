use super::ingest::hash_file_blake3;
use super::*;
use std::fs;
use std::path::Path;
use rusqlite::params;
use wing_photovault_core::model::{ExtractedMetadata, FileRole, HashAlgorithm, MediaKind};
use crate::model::UpsertFileInput;
use crate::repo::storage::IdentityRequirement;
use crate::Database;

fn seed_host(db: &Database, id: &str) {
    db.conn()
        .execute(
            "INSERT INTO hosts (id, name, os, created_at, updated_at)
                 VALUES (?1, 'Workstation', 'windows', 1000, 1000)",
            params![id],
        )
        .unwrap();
}

fn seed_storage(db: &Database, id: &str, tier: &str, access_mode: &str) -> i64 {
    db.conn()
        .execute(
            "INSERT INTO storage_config (
                    id, media_type, tier, created_at, updated_at, access_mode, retired
                 ) VALUES (?1, 'ssd', ?2, 1000, 1000, ?3, 0)",
            params![id, tier, access_mode],
        )
        .unwrap();
    db.conn().last_insert_rowid()
}

fn seed_online_probe(db: &Database, sk: i64, host_id: &str, root: &str) {
    db.conn()
        .execute(
            "INSERT INTO storage_mounts (storage_key, host_id, root_path, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 1000, 1000)",
            params![sk, host_id, root],
        )
        .unwrap();
    db.conn()
        .execute(
            "INSERT INTO mount_probe (storage_key, host_id, probe_id, checked_at, state)
                 VALUES (?1, ?2, 'p1', 1000, 'online')",
            params![sk, host_id],
        )
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
fn file_input(
    storage_id: &str,
    rel_path: &str,
    file_name: &str,
    file_stem: &str,
    ext: &str,
    media_kind: MediaKind,
    format: &str,
    role: FileRole,
    hash_hex: &str,
    byte_size: u64,
    meta: Option<ExtractedMetadata>,
) -> UpsertFileInput {
    UpsertFileInput {
        storage_id: storage_id.into(),
        rel_path: rel_path.into(),
        file_name: file_name.into(),
        file_stem: file_stem.into(),
        ext: ext.into(),
        byte_size,
        mtime_ns: 1000,
        ctime_ns: None,
        media_kind,
        format: format.into(),
        role,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash_hex.into(),
        partial_hash: None,
        metadata: meta,
    }
}

#[test]
fn scan_new_incremental_duplicates_raw_jpeg_sidecars_multi_copy_and_rerun_idempotency() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
    let _sk_bak = seed_storage(&db, "bak_1", "backup", "managed");
    seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

    let run1 = db.start_scan_run("hot_1", "full").unwrap();

    // 1. New RAW + JPEG pair + XMP sidecar + companion video + duplicate copy on bak_1.
    let batch = vec![
        file_input(
            "hot_1",
            "2026/IMG_0001.CR3",
            "IMG_0001.CR3",
            "IMG_0001",
            ".cr3",
            MediaKind::Raw,
            "cr3",
            FileRole::Original,
            "raw1111111111111",
            5000,
            Some(ExtractedMetadata {
                extractor: "native-cr3".into(),
                captured_at: Some("2026-06-01T12:00:00".into()),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            }),
        ),
        file_input(
            "hot_1",
            "2026/IMG_0001.JPG",
            "IMG_0001.JPG",
            "IMG_0001",
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            "jpg1111111111111",
            2000,
            Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some("2026-06-01T12:00:00".into()),
                captured_subsec: Some("07".into()),
                captured_offset_minutes: Some(540),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            }),
        ),
        file_input(
            "hot_1",
            "2026/IMG_0001.xmp",
            "IMG_0001.xmp",
            "IMG_0001",
            ".xmp",
            MediaKind::Other,
            "xmp",
            FileRole::Original,
            "xmp1111111111111",
            300,
            None,
        ),
        file_input(
            "hot_1",
            "2026/MVI_0002.MP4",
            "MVI_0002.MP4",
            "MVI_0002",
            ".mp4",
            MediaKind::Video,
            "mp4",
            FileRole::Original,
            "vid2222222222222",
            9000,
            Some(ExtractedMetadata {
                extractor: "exiftool".into(),
                captured_at: Some("2026-06-01T12:05:00".into()),
                duration_ms: Some(4500),
                fps: Some(29.97),
                ..Default::default()
            }),
        ),
    ];
    let bak_batch = vec![
        // Duplicate backup copy of the RAW on bak_1 (MUST reuse the same Asset, no duplicate Asset!)
        file_input(
            "bak_1",
            "2026/IMG_0001.CR3",
            "IMG_0001.CR3",
            "IMG_0001",
            ".cr3",
            MediaKind::Raw,
            "cr3",
            FileRole::Backup,
            "raw1111111111111",
            5000,
            None,
        ),
    ];

    let rep1 = db.upsert_scanned_batch(&batch, run1).unwrap();
    assert_eq!(rep1.added, 4);
    assert_eq!(rep1.updated, 0);
    assert_eq!(rep1.replaced, 0);
    let run_bak1 = db.start_scan_run("bak_1", "full").unwrap();
    let rep_bak1 = db.upsert_scanned_batch(&bak_batch, run_bak1).unwrap();
    assert_eq!(rep_bak1.added, 1);
    assert_eq!(db.count_live_assets().unwrap(), 3); // RAW, JPG, Video (XMP unlinked)

    // Pair RAW + JPEG -> merges JPG Asset into RAW Asset with permanent redirect,
    // and B2 Stage-2 refinement picks JPG (same second + subsec "07" + offset +540)!
    let pair = db.pair_raw_jpeg_assets("hot_1").unwrap();
    assert_eq!(pair.pairs_merged, 1);
    assert_eq!(db.count_live_assets().unwrap(), 2); // Paired photo + Video

    // Link XMP sidecar -> attaches cleanly to the paired photo Asset!
    let sc = db.link_sidecar_files("hot_1").unwrap();
    assert_eq!(sc.linked, 1);
    assert!(sc.conflicts.is_empty());

    let db = db.with_host("pc-1");
    let (st1, cov1, stats1) = db.refresh_standard_summaries().unwrap();
    assert_eq!(st1.total_assets, 2);
    assert_eq!(st1.total_present_files, 5);
    assert_eq!(cov1.backed_up_contents, 1);

    // 2. Re-running the EXACT same batch + pair + sidecar link MUST be 100% idempotent!
    let run2 = db.start_scan_run("hot_1", "incremental").unwrap();
    let rep2 = db.upsert_scanned_batch(&batch, run2).unwrap();
    assert_eq!(rep2.added, 0);
    assert_eq!(rep2.updated, 4);
    assert_eq!(rep2.replaced, 0);
    let run_bak2 = db.start_scan_run("bak_1", "incremental").unwrap();
    let rep_bak2 = db.upsert_scanned_batch(&bak_batch, run_bak2).unwrap();
    assert_eq!(rep_bak2.added, 0);
    assert_eq!(rep_bak2.updated, 1);
    assert_eq!(db.pair_raw_jpeg_assets("hot_1").unwrap().pairs_merged, 0);
    assert_eq!(db.link_sidecar_files("hot_1").unwrap().linked, 0);

    let (st2, cov2, stats2) = db.refresh_standard_summaries().unwrap();
    assert_eq!(serde_json::to_value(&st1).unwrap(), serde_json::to_value(&st2).unwrap());
    assert_eq!(serde_json::to_value(&cov1).unwrap(), serde_json::to_value(&cov2).unwrap());
    assert_eq!(serde_json::to_value(&stats1).unwrap(), serde_json::to_value(&stats2).unwrap());

    // 3. Same-path replacement (different hash at hot_1/2026/MVI_0002.MP4) creates a distinct
    //    Content & Asset instead of silently mutating the old Content!
    let replaced_item = file_input(
        "hot_1",
        "2026/MVI_0002.MP4",
        "MVI_0002.MP4",
        "MVI_0002",
        ".mp4",
        MediaKind::Video,
        "mp4",
        FileRole::Original,
        "vid2222222222999",
        9500,
        None,
    );
    let rep3 = db.upsert_scanned_batch(&[replaced_item], run2).unwrap();
    assert_eq!(rep3.updated, 1);
    assert_eq!(rep3.replaced, 1);
    assert_eq!(db.count_live_assets().unwrap(), 3);

    // 4. Offline/unobserved storage MUST refuse mark_unseen_as_missing (offline != missing)!
    assert!(db.mark_unseen_as_missing("bak_1", "pc-1", run2).is_err());
    // Online storage hot_1 marks unseen files cleanly (only the 1 replaced file was in run2? no, batch was also in run2).
    let run3 = db.start_scan_run("hot_1", "full").unwrap();
    let marked = db.mark_unseen_as_missing("hot_1", "pc-1", run3).unwrap();
    assert_eq!(marked, 4);
}

#[test]
fn ingest_respects_dry_run_refuses_differing_overwrite_and_preserves_source_and_journal_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let src_dir = dir.path().join("sd_card");
    let dst_dir = dir.path().join("hot_vault");
    let ro_dir = dir.path().join("ro_vault");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    fs::create_dir_all(&ro_dir).unwrap();

    let src_file = src_dir.join("IMG_100.JPG");
    fs::write(&src_file, b"original-photo-bytes-100").unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
    let sk_ro = seed_storage(&db, "ro_1", "backup", "read_only");
    seed_online_probe(&db, sk_hot, "pc-1", dst_dir.to_str().unwrap());
    seed_online_probe(&db, sk_ro, "pc-1", ro_dir.to_str().unwrap());
    let run_id = db.start_scan_run("hot_1", "ingest").unwrap();

    // 1. dry_run performs ZERO filesystem writes and ZERO DB writes!
    let gen_before = db.catalog_generation().unwrap();
    let dry = db
        .ingest_file_to_storage(&IngestFileRequest {
            op_group_id: "ing-dry",
            host_id: "pc-1",
            dst_storage_id: "hot_1",
            expected_dst_root: Some(&dst_dir),
            dst_rel_path: "2026/IMG_100.JPG",
            src_path: &src_file,
            scan_run_id: run_id,
            media_kind: MediaKind::Image,
            format: "jpg",
            metadata: None,
            identity_req: IdentityRequirement::AllowUnregistered,
            dry_run: true,
        })
        .unwrap();
    assert!(dry.dry_run);
    assert!(!dst_dir.join("2026/IMG_100.JPG").exists());
    assert_eq!(db.count_live_assets().unwrap(), 0);
    assert_eq!(db.catalog_generation().unwrap(), gen_before);
    assert_eq!(db.count_pending_journal().unwrap(), 0);

    // 2. Real ingest copies, verifies, registers in DB, commits journal, and preserves source!
    let real = db
        .ingest_file_to_storage(&IngestFileRequest {
            op_group_id: "ing-1",
            host_id: "pc-1",
            dst_storage_id: "hot_1",
            expected_dst_root: Some(&dst_dir),
            dst_rel_path: "2026/IMG_100.JPG",
            src_path: &src_file,
            scan_run_id: run_id,
            media_kind: MediaKind::Image,
            format: "jpg",
            metadata: None,
            identity_req: IdentityRequirement::AllowUnregistered,
            dry_run: false,
        })
        .unwrap();
    assert!(!real.skipped_duplicate);
    assert!(src_file.exists(), "source file must never be deleted");
    assert!(dst_dir.join("2026/IMG_100.JPG").exists());
    assert_eq!(db.count_live_assets().unwrap(), 1);
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());

    // 3. Re-ingesting the same file skips as duplicate without creating a second Asset!
    let dup = db
        .ingest_file_to_storage(&IngestFileRequest {
            op_group_id: "ing-dup",
            host_id: "pc-1",
            dst_storage_id: "hot_1",
            expected_dst_root: None,
            dst_rel_path: "2026/IMG_100_copy.JPG",
            src_path: &src_file,
            scan_run_id: run_id,
            media_kind: MediaKind::Image,
            format: "jpg",
            metadata: None,
            identity_req: IdentityRequirement::AllowUnregistered,
            dry_run: false,
        })
        .unwrap();
    assert!(dup.skipped_duplicate);
    assert!(!dst_dir.join("2026/IMG_100_copy.JPG").exists());
    assert_eq!(db.count_live_assets().unwrap(), 1);

    // 4. Differing content at destination MUST be refused (never overwrite)!
    let src_other = src_dir.join("IMG_OTHER.JPG");
    fs::write(&src_other, b"completely-different-photo-bytes").unwrap();
    assert!(db
        .ingest_file_to_storage(&IngestFileRequest {
            op_group_id: "ing-conflict",
            host_id: "pc-1",
            dst_storage_id: "hot_1",
            expected_dst_root: None,
            dst_rel_path: "2026/IMG_100.JPG",
            src_path: &src_other,
            scan_run_id: run_id,
            media_kind: MediaKind::Image,
            format: "jpg",
            metadata: None,
            identity_req: IdentityRequirement::AllowUnregistered,
            dry_run: false,
        })
        .is_err());
    assert_eq!(
        fs::read(dst_dir.join("2026/IMG_100.JPG")).unwrap(),
        b"original-photo-bytes-100"
    );
    assert!(src_other.exists());

    // 5. Read-only storage MUST be refused Fail Closed (in BOTH dry_run and real mode)!
    for dry_flag in [true, false] {
        assert!(db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-ro",
                host_id: "pc-1",
                dst_storage_id: "ro_1",
                expected_dst_root: Some(&ro_dir),
                dst_rel_path: "2026/IMG_OTHER.JPG",
                src_path: &src_other,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: dry_flag,
            })
            .is_err());
    }
    assert!(!ro_dir.join("2026").exists());

    // 6. Mid-flight DB failure preserves original source AND records 'failed' journal for recovery!
    db.conn()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_ingest_files BEFORE INSERT ON files
                 BEGIN SELECT RAISE(ABORT, 'simulated mid-ingest DB failure'); END;",
        )
        .unwrap();
    assert!(db
        .ingest_file_to_storage(&IngestFileRequest {
            op_group_id: "ing-fail",
            host_id: "pc-1",
            dst_storage_id: "hot_1",
            expected_dst_root: None,
            dst_rel_path: "2026/IMG_FAIL.JPG",
            src_path: &src_other,
            scan_run_id: run_id,
            media_kind: MediaKind::Image,
            format: "jpg",
            metadata: None,
            identity_req: IdentityRequirement::AllowUnregistered,
            dry_run: false,
        })
        .is_err());
    assert!(src_other.exists(), "source must be preserved on mid-flight failure");
    assert_eq!(db.list_failed_journal_ids_by_group("ing-fail").unwrap().len(), 1);
    assert_eq!(db.count_pending_journal().unwrap(), 0);
    assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
}

#[test]
fn review_p1_1_ingest_enforces_live_host_mount_root_and_authorizes_dry_run_before_mkdir() {
    let dir = tempfile::tempdir().unwrap();
    let src_dir = dir.path().join("sd");
    let registered_dir = dir.path().join("registered");
    let other_dir = dir.path().join("other");
    let offline_dir = dir.path().join("offline_missing");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&registered_dir).unwrap();
    fs::create_dir_all(&other_dir).unwrap();
    let src_file = src_dir.join("x.jpg");
    fs::write(&src_file, b"photo-x").unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot", "hot", "managed");
    let sk_off = seed_storage(&db, "off_hot", "hot", "managed");
    seed_online_probe(&db, sk_hot, "pc-1", registered_dir.to_str().unwrap());
    seed_online_probe(&db, sk_off, "pc-1", offline_dir.to_str().unwrap());
    let run_id = db.start_scan_run("hot", "ingest").unwrap();

    // 1. Mismatched expected_dst_root ('other' != 'registered') MUST be refused in BOTH dry_run and real!
    for dry_flag in [true, false] {
        let err = db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-wrong-root",
                host_id: "pc-1",
                dst_storage_id: "hot",
                expected_dst_root: Some(&other_dir),
                dst_rel_path: "2026/x.jpg",
                src_path: &src_file,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: dry_flag,
            })
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not match verified mount root"), "got: {err}");
    }
    assert!(!other_dir.join("2026").exists());
    assert!(!registered_dir.join("2026").exists());
    assert_eq!(db.count_live_assets().unwrap(), 0);

    // 2. Offline storage (mount root does not exist on disk) MUST be refused in BOTH dry_run and real
    //    BEFORE creating any directory!
    for dry_flag in [true, false] {
        assert!(db
            .ingest_file_to_storage(&IngestFileRequest {
                op_group_id: "ing-offline",
                host_id: "pc-1",
                dst_storage_id: "off_hot",
                expected_dst_root: None,
                dst_rel_path: "2026/x.jpg",
                src_path: &src_file,
                scan_run_id: run_id,
                media_kind: MediaKind::Image,
                format: "jpg",
                metadata: None,
                identity_req: IdentityRequirement::AllowUnregistered,
                dry_run: dry_flag,
            })
            .is_err());
    }
    assert!(!offline_dir.exists());
}

#[test]
fn review_p1_2_ingest_concurrent_different_destination_fails_closed_with_actual_hash() {
    let dir = tempfile::tempdir().unwrap();
    let src_dir = dir.path().join("sd");
    let dst_dir = dir.path().join("hot_vault");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let src_file = src_dir.join("abc.jpg");
    fs::write(&src_file, b"abc").unwrap();

    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
    seed_online_probe(&db, sk_hot, "pc-1", dst_dir.to_str().unwrap());
    let run_id = db.start_scan_run("hot_1", "ingest").unwrap();

    // Simulate another process writing DIFFERENT content ("xyz") to dst_path RIGHT AFTER
    // pre-check & Planned journal, before copy_res checks dst_path.try_exists().
    let req = IngestFileRequest {
        op_group_id: "ing-race",
        host_id: "pc-1",
        dst_storage_id: "hot_1",
        expected_dst_root: Some(&dst_dir),
        dst_rel_path: "2026/race.jpg",
        src_path: &src_file,
        scan_run_id: run_id,
        media_kind: MediaKind::Image,
        format: "jpg",
        metadata: None,
        identity_req: IdentityRequirement::AllowUnregistered,
        dry_run: false,
    };
    let err = db
        .ingest_file_to_storage_inner(
            &req,
            Some(|dst_path: &Path| {
                fs::create_dir_all(dst_path.parent().unwrap()).unwrap();
                fs::write(dst_path, b"xyz").unwrap();
            }),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("differing content"), "got: {err}");

    // Disk file MUST remain "xyz" untouched, DB MUST have 0 files/assets,
    // and journal MUST be 'failed' with actual_hash == hash("xyz")!
    assert_eq!(fs::read(dst_dir.join("2026/race.jpg")).unwrap(), b"xyz");
    assert_eq!(db.count_live_assets().unwrap(), 0);
    let (_, xyz_hash) = hash_file_blake3(&dst_dir.join("2026/race.jpg")).unwrap();
    let failed_ids = db.list_failed_journal_ids_by_group("ing-race").unwrap();
    assert_eq!(failed_ids.len(), 1);
    let jrow = db.get_journal_entry(failed_ids[0]).unwrap().unwrap();
    assert_eq!(jrow.state, "failed");
    assert_eq!(jrow.actual_hash.as_deref(), Some(xyz_hash.as_str()));
    assert_eq!(db.count_pending_journal().unwrap(), 0);
}

#[test]
fn review_p1_3_mark_unseen_rejects_unknown_other_storage_and_ineligible_scan_run_ids() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_a = seed_storage(&db, "hot_a", "hot", "managed");
    let sk_b = seed_storage(&db, "hot_b", "hot", "managed");
    seed_online_probe(&db, sk_a, "pc-1", "D:/HotA");
    seed_online_probe(&db, sk_b, "pc-1", "D:/HotB");

    let run_a = db.start_scan_run("hot_a", "full").unwrap();
    let run_b = db.start_scan_run("hot_b", "full").unwrap();

    db.upsert_scanned_batch(
        &[file_input(
            "hot_a",
            "2026/a.jpg",
            "a.jpg",
            "a",
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            "hash_a_1111111111",
            1000,
            None,
        )],
        run_a,
    )
    .unwrap();

    let run_a_ingest = db.start_scan_run("hot_a", "ingest").unwrap();

    // 1. Unknown scan_run_id -> refused!
    assert!(db.mark_unseen_as_missing("hot_a", "pc-1", 999_999).is_err());
    // 2. Scan run belonging to ANOTHER storage (hot_b) -> refused!
    assert!(db.mark_unseen_as_missing("hot_a", "pc-1", run_b).is_err());
    // 3. Ineligible mode ('ingest') on hot_a -> refused!
    assert!(db.mark_unseen_as_missing("hot_a", "pc-1", run_a_ingest).is_err());

    // Present file on hot_a MUST remain 'present'!
    assert_eq!(db.scan_file_count("hot_a").unwrap(), 1);
}

#[test]
fn review_p1_4_pair_raw_jpeg_never_transitively_merges_distinct_raws_via_shared_jpeg_across_reruns() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
    seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");
    let run1 = db.start_scan_run("hot_1", "full").unwrap();

    // Two distinct RAWs in a/ and b/ sharing the EXACT SAME JPEG content hash!
    let batch = vec![
        file_input(
            "hot_1",
            "a/x.cr3",
            "x.cr3",
            "x",
            ".cr3",
            MediaKind::Raw,
            "cr3",
            FileRole::Original,
            "raw_a_1111111111",
            5000,
            None,
        ),
        file_input(
            "hot_1",
            "b/x.cr3",
            "x.cr3",
            "x",
            ".cr3",
            MediaKind::Raw,
            "cr3",
            FileRole::Original,
            "raw_b_2222222222",
            5100,
            None,
        ),
        file_input(
            "hot_1",
            "a/x.jpg",
            "x.jpg",
            "x",
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            "shared_jpg_33333",
            1200,
            None,
        ),
        file_input(
            "hot_1",
            "b/x.jpg",
            "x.jpg",
            "x",
            ".jpg",
            MediaKind::Image,
            "jpg",
            FileRole::Original,
            "shared_jpg_33333",
            1200,
            None,
        ),
    ];
    db.upsert_scanned_batch(&batch, run1).unwrap();
    assert_eq!(db.count_live_assets().unwrap(), 3); // raw_a, raw_b, shared_jpg

    let before_assets = db.list_live_assets().unwrap();
    let before_public_ids: Vec<String> = before_assets.iter().map(|a| a.public_id.clone()).collect();

    // Run pair_raw_jpeg_assets TWICE: shared JPEG has 2 distinct RAW partners -> MUST skip on BOTH runs!
    let p1 = db.pair_raw_jpeg_assets("hot_1").unwrap();
    assert_eq!(p1.pairs_merged, 0);
    assert!(p1.ambiguous_skipped >= 2);
    let p2 = db.pair_raw_jpeg_assets("hot_1").unwrap();
    assert_eq!(p2.pairs_merged, 0);
    assert!(p2.ambiguous_skipped >= 2);

    // Both RAWs and shared JPEG keep their exact original Asset IDs and public_ids!
    assert_eq!(db.count_live_assets().unwrap(), 3);
    let after_public_ids: Vec<String> = db
        .list_live_assets()
        .unwrap()
        .into_iter()
        .map(|a| a.public_id)
        .collect();
    assert_eq!(before_public_ids, after_public_ids);
}

#[test]
fn rereview_p1_1_mark_unseen_rejects_stale_scan_run_and_preserves_newer_scan_files() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
    seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

    // Start full scan A and register 2 files.
    let run_a = db.start_scan_run("hot_1", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            file_input(
                "hot_1",
                "2026/a1.jpg",
                "a1.jpg",
                "a1",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "hash_a1_11111111",
                1000,
                None,
            ),
            file_input(
                "hot_1",
                "2026/a2.jpg",
                "a2.jpg",
                "a2",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "hash_a2_22222222",
                1100,
                None,
            ),
        ],
        run_a,
    )
    .unwrap();

    // Start newer full scan B on the SAME storage and register 2 additional files.
    let run_b = db.start_scan_run("hot_1", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            file_input(
                "hot_1",
                "2026/b1.jpg",
                "b1.jpg",
                "b1",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "hash_b1_33333333",
                1200,
                None,
            ),
            file_input(
                "hot_1",
                "2026/b2.jpg",
                "b2.jpg",
                "b2",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "hash_b2_44444444",
                1300,
                None,
            ),
        ],
        run_b,
    )
    .unwrap();

    // Delayed missing-detection using stale scan_run A MUST be rejected Fail Closed!
    let err = db
        .mark_unseen_as_missing("hot_1", "pc-1", run_a)
        .unwrap_err()
        .to_string();
    assert!(err.contains("superseded"), "got: {err}");

    // Files registered by scan B (and scan A) MUST remain 'present'!
    assert_eq!(db.scan_file_count("hot_1").unwrap(), 4);
    let b_present: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM files
                 WHERE storage_key = ?1
                   AND rel_path IN ('2026/b1.jpg', '2026/b2.jpg')
                   AND presence = 'present'",
            params![sk_hot],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(b_present, 2);
}

#[test]
fn rereview_p1_2_pair_raw_jpeg_skips_staged_second_jpeg_when_raw_asset_already_has_jpeg() {
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
    seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

    // Stage 1: register a/x.cr3 + a/x.jpg and pair them.
    let run1 = db.start_scan_run("hot_1", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            file_input(
                "hot_1",
                "a/x.cr3",
                "x.cr3",
                "x",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "same_raw_11111111",
                5000,
                None,
            ),
            file_input(
                "hot_1",
                "a/x.jpg",
                "x.jpg",
                "x",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "jpg_a_2222222222",
                1200,
                None,
            ),
        ],
        run1,
    )
    .unwrap();
    let p1 = db.pair_raw_jpeg_assets("hot_1").unwrap();
    assert_eq!(p1.pairs_merged, 1);
    assert_eq!(db.count_live_assets().unwrap(), 1);

    // Stage 2: add b/x.cr3 (SAME RAW hash) + b/x.jpg (DIFFERENT JPEG hash).
    let run2 = db.start_scan_run("hot_1", "incremental").unwrap();
    db.upsert_scanned_batch(
        &[
            file_input(
                "hot_1",
                "b/x.cr3",
                "x.cr3",
                "x",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "same_raw_11111111",
                5000,
                None,
            ),
            file_input(
                "hot_1",
                "b/x.jpg",
                "x.jpg",
                "x",
                ".jpg",
                MediaKind::Image,
                "jpg",
                FileRole::Original,
                "jpg_b_3333333333",
                1300,
                None,
            ),
        ],
        run2,
    )
    .unwrap();
    assert_eq!(db.count_live_assets().unwrap(), 2);

    let before_assets = db.list_live_assets().unwrap();
    let before_public_ids: Vec<String> =
        before_assets.iter().map(|a| a.public_id.clone()).collect();
    let b_jpg_aid: i64 = db
        .conn
        .query_row(
            "SELECT asset_id FROM files WHERE storage_key = ?1 AND rel_path = 'b/x.jpg'",
            params![sk_hot],
            |r| r.get(0),
        )
        .unwrap();
    let b_jpg_pub: String = db
        .conn
        .query_row(
            "SELECT public_id FROM assets WHERE id = ?1",
            params![b_jpg_aid],
            |r| r.get(0),
        )
        .unwrap();

    // Run pair_raw_jpeg_assets TWICE: RAW Asset already owns a/x.jpg -> MUST skip b/x.jpg!
    let p2 = db.pair_raw_jpeg_assets("hot_1").unwrap();
    assert_eq!(p2.pairs_merged, 0);
    assert_eq!(p2.ambiguous_skipped, 1);
    let p3 = db.pair_raw_jpeg_assets("hot_1").unwrap();
    assert_eq!(p3.pairs_merged, 0);
    assert_eq!(p3.ambiguous_skipped, 1);

    // Existing pair and b/x.jpg MUST keep independent Assets, public_ids, and no redirect for b/x.jpg!
    assert_eq!(db.count_live_assets().unwrap(), 2);
    let after_public_ids: Vec<String> = db
        .list_live_assets()
        .unwrap()
        .into_iter()
        .map(|a| a.public_id)
        .collect();
    assert_eq!(before_public_ids, after_public_ids);
    let b_jpg_aid_after: i64 = db
        .conn
        .query_row(
            "SELECT asset_id FROM files WHERE storage_key = ?1 AND rel_path = 'b/x.jpg'",
            params![sk_hot],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(b_jpg_aid_after, b_jpg_aid);
    let redirected: i64 = db
        .conn
        .query_row(
            "SELECT COUNT(*) FROM asset_redirects WHERE public_id = ?1",
            params![b_jpg_pub],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(redirected, 0);
}

#[test]
fn rereview2_p1_stale_scan_touch_and_upsert_rejected_so_latest_scan_never_marks_present_as_missing()
{
    let db = Database::open_in_memory().unwrap();
    seed_host(&db, "pc-1");
    let sk_hot = seed_storage(&db, "hot_1", "hot", "managed");
    seed_online_probe(&db, sk_hot, "pc-1", "D:/Hot");

    // 1. Register x.jpg in initial scan #1.
    let run_init = db.start_scan_run("hot_1", "full").unwrap();
    let x_item = file_input(
        "hot_1",
        "2026/x.jpg",
        "x.jpg",
        "x",
        ".jpg",
        MediaKind::Image,
        "jpg",
        FileRole::Original,
        "hash_x_1111111111",
        1000,
        None,
    );
    db.upsert_scanned_batch(std::slice::from_ref(&x_item), run_init)
        .unwrap();
    let (file_id, orig_content_id, orig_asset_id): (i64, i64, i64) = db
        .conn
        .query_row(
            "SELECT id, content_id, asset_id FROM files
                 WHERE storage_key = ?1 AND rel_path = '2026/x.jpg'",
            params![sk_hot],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();

    // 2. Start full scan A (id 2) and then newer full scan B (id 3).
    let run_a = db.start_scan_run("hot_1", "full").unwrap();
    let run_b = db.start_scan_run("hot_1", "full").unwrap();
    assert!(run_b > run_a);

    // 3. Scan B touches x.jpg as unchanged -> last_seen_scan_id becomes run_b.
    db.touch_unchanged_files(&[file_id], run_b).unwrap();

    // 4a. Delayed touch_unchanged_files from stale scan A MUST be rejected!
    let err_touch = db
        .touch_unchanged_files(&[file_id], run_a)
        .unwrap_err()
        .to_string();
    assert!(err_touch.contains("superseded"), "got: {err_touch}");

    // 4b. Delayed upsert_scanned_batch from stale scan A (both same content and older/different
    //     content) MUST be rejected completely without reverting last_seen_scan_id, content, or asset!
    let err_upsert_same = db
        .upsert_scanned_batch(std::slice::from_ref(&x_item), run_a)
        .unwrap_err()
        .to_string();
    assert!(
        err_upsert_same.contains("superseded"),
        "got: {err_upsert_same}"
    );

    let stale_other_item = file_input(
        "hot_1",
        "2026/x.jpg",
        "x.jpg",
        "x",
        ".jpg",
        MediaKind::Image,
        "jpg",
        FileRole::Original,
        "stale_old_hash_999",
        999,
        None,
    );
    let err_upsert_diff = db
        .upsert_scanned_batch(&[stale_other_item], run_a)
        .unwrap_err()
        .to_string();
    assert!(
        err_upsert_diff.contains("superseded"),
        "got: {err_upsert_diff}"
    );

    // Verify file row still reflects scan B and original content/asset untouched.
    let (seen_id, cid_after, aid_after): (i64, i64, i64) = db
        .conn
        .query_row(
            "SELECT last_seen_scan_id, content_id, asset_id FROM files WHERE id = ?1",
            params![file_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(seen_id, run_b);
    assert_eq!(cid_after, orig_content_id);
    assert_eq!(aid_after, orig_asset_id);

    // 5. Latest scan B runs mark_unseen_as_missing -> MUST mark 0 files and keep x.jpg 'present'!
    let marked = db.mark_unseen_as_missing("hot_1", "pc-1", run_b).unwrap();
    assert_eq!(marked, 0);
    assert_eq!(db.scan_file_count("hot_1").unwrap(), 1);
}

#[test]
fn scan_and_reextraction_preserve_raw_json_and_roll_back_invalid_metadata() {
    let db = Database::open_in_memory().unwrap();
    seed_storage(&db, "src", "hot", "managed");
    let run = db.start_scan_run("src", "full").unwrap();
    let item = |stem: &str, meta| {
        file_input(
            "src",
            &format!("{stem}.jpg"),
            &format!("{stem}.jpg"),
            stem,
            ".jpg",
            MediaKind::Image,
            "jpeg",
            FileRole::Original,
            stem,
            128,
            Some(meta),
        )
    };
    let raw = r#"{"camera":"A"}"#;
    let original = ExtractedMetadata {
        extractor: "native".into(),
        camera_model: Some("A".into()),
        raw_json: Some(raw.into()),
        ..Default::default()
    };
    db.upsert_scanned_batch(&[item("first", original.clone())], run)
        .unwrap();
    let (id, asset): (i64, i64) = db
        .conn()
        .query_row(
            "SELECT content_id, asset_id FROM files WHERE rel_path='first.jpg'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let state = || {
        db.conn()
            .query_row(
                "SELECT m.camera_model, m.raw_json, a.camera_model FROM content_metadata m
         JOIN assets a ON a.id=?1 WHERE m.content_id=?2",
                params![asset, id],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .unwrap()
    };
    assert_eq!(state(), (Some("A".into()), raw.into(), Some("A".into())));
    let generation = db.catalog_generation().unwrap();
    let update = ExtractedMetadata {
        extractor: "updated".into(),
        ..Default::default()
    };
    let report = db.upsert_content_metadata(id, &update).unwrap().unwrap();
    assert_eq!(report.new_catalog_generation, generation + 1);
    assert_eq!(db.get_chosen_content(asset).unwrap(), Some(id));
    assert_eq!(state(), (None, raw.into(), None));

    let bad = ExtractedMetadata {
        extractor: " ".into(),
        ..Default::default()
    };
    assert!(db.upsert_content_metadata(id, &bad).is_err());
    assert!(db
        .upsert_scanned_batch(&[item("first", original), item("bad", bad)], run)
        .is_err());
    assert_eq!(state(), (None, raw.into(), None));
    assert_eq!(db.catalog_generation().unwrap(), generation + 1);
    assert_eq!(
        db.conn()
            .query_row("SELECT COUNT(*) FROM contents", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn scanned_candidates_keep_query_order_and_conflict_sides() {
    let db = Database::open_in_memory().unwrap();
    for (storage, tier) in [("src", "hot"), ("dst", "backup")] {
        seed_storage(&db, storage, tier, "managed");
        let run = db.start_scan_run(storage, "full").unwrap();
        let files = ["z", "a"].map(|stem| {
            let name = format!("{stem}.jpg");
            file_input(
                storage,
                &name,
                &name,
                stem,
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                &format!("{storage}-{stem}"),
                128,
                None,
            )
        });
        db.upsert_scanned_batch(&files, run).unwrap();
    }
    let sync = db
        .select_sync_backup_candidates_filtered(
            "dst",
            "dst",
            Some("src"),
            None,
            None,
            None,
            false,
            false,
            None,
        )
        .unwrap();
    let restore = db
        .select_backup_restore_candidates_filtered("dst", None, None, None, None, None, false, None)
        .unwrap();
    assert_eq!(
        sync.iter().map(|x| x.hash_hex.as_str()).collect::<Vec<_>>(),
        ["src-z", "src-a"]
    );
    assert_eq!(
        restore
            .iter()
            .map(|x| x.hash_hex.as_str())
            .collect::<Vec<_>>(),
        ["dst-a", "dst-z"]
    );
    for row in sync.iter().chain(&restore) {
        assert_eq!(row.byte_size, 128);
        assert_eq!(row.ctime_ns, None);
        assert_eq!(row.partial_hash, None);
        assert_eq!(row.media_kind, MediaKind::Image);
    }
    for pairs in [
        db.list_all_managed_conflicts(&["src"], None).unwrap(),
        db.list_same_path_conflicts("src", "dst", None).unwrap(),
    ] {
        assert_eq!(pairs.len(), 2);
        for ((src, dst), name) in pairs.iter().zip(["a.jpg", "z.jpg"]) {
            for (side, storage) in [(src, "src"), (dst, "dst")] {
                let detail = db.get_file_conflict_detail(storage, name).unwrap().unwrap();
                assert_eq!(side.storage_id, storage);
                assert_eq!(side.rel_path, name);
                assert_eq!(
                    serde_json::to_value(side).unwrap(),
                    serde_json::to_value(detail).unwrap()
                );
            }
        }
    }
}

mod external;
