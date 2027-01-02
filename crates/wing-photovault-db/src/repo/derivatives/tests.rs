use std::path::PathBuf;

use wing_photovault_core::config::StorageConfig;
use wing_photovault_core::model::{
    AccessMode, BackupMode, ExtractedMetadata, FileRole, HashAlgorithm, MediaKind, MediaType,
    StorageStatus, StorageTier,
};

use super::matching::{derivative_stem_matches, has_conflicting_camera_frame_stems};
use crate::model::{DerivativeConfidence, DerivativeLinkOptions, UpsertFileInput};
use crate::Database;

fn setup_hot_db() -> (Database, i64) {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let hot = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from("I:/Pictures"),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        priority: Some(100),
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some("pc".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&hot, "h1", StorageStatus::Online)
        .unwrap();
    let run = db.start_scan_run("ssd_hot", "full").unwrap();
    (db, run)
}

#[allow(clippy::too_many_arguments)]
fn mk_item(
    rel_path: &str,
    media_kind: MediaKind,
    format: &str,
    hash: &str,
    byte_size: u64,
    captured_at: Option<&str>,
    subsec: Option<&str>,
    camera_model: Option<&str>,
    camera_serial: Option<&str>,
    width: Option<i64>,
    height: Option<i64>,
    duration_ms: Option<i64>,
) -> UpsertFileInput {
    let file_name = rel_path.rsplit('/').next().unwrap().to_string();
    let (file_stem, ext) = match file_name.rfind('.') {
        Some(idx) => (
            file_name[..idx].to_string(),
            file_name[idx..].to_ascii_lowercase(),
        ),
        None => (file_name.clone(), String::new()),
    };
    UpsertFileInput {
        storage_id: "ssd_hot".into(),
        rel_path: rel_path.into(),
        file_name,
        file_stem,
        ext,
        byte_size,
        mtime_ns: 1_700_000_000_000_000_000,
        ctime_ns: None,
        media_kind,
        format: format.into(),
        role: FileRole::Original,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash.into(),
        partial_hash: None,
        metadata: Some(ExtractedMetadata {
            extractor: "test".into(),
            captured_at: captured_at.map(str::to_string),
            captured_subsec: subsec.map(str::to_string),
            camera_model: camera_model.map(str::to_string),
            camera_serial: camera_serial.map(str::to_string),
            width,
            height,
            duration_ms,
            ..Default::default()
        }),
    }
}

#[test]
fn dcf_burst_conflict_and_stem_boundary_helpers_behave_consistently() {
    assert!(derivative_stem_matches("1M5A1060-Edit", "1M5A1060"));
    assert!(derivative_stem_matches("IMG_1364_1920x1200", "IMG_1364"));
    assert!(!derivative_stem_matches("1M5A10601", "1M5A1060"));
    assert!(!derivative_stem_matches("abc_extra", "abc"));

    // High-speed burst adjacent frames conflict even at identical timestamp/subsec
    assert!(has_conflicting_camera_frame_stems(
        ["1M5A6388"],
        ["1M5A6387"]
    ));
    // Canon AdobeRGB `_MG_` matches `IMG_` on same frame, conflicts on different frame
    assert!(!has_conflicting_camera_frame_stems(
        ["_MG_1234_edit"],
        ["IMG_1234"]
    ));
    assert!(has_conflicting_camera_frame_stems(
        ["_MG_1235_edit"],
        ["IMG_1234"]
    ));
    // Legacy Canon `NNN_MMMM` folder-rollover burst conflict
    assert!(has_conflicting_camera_frame_stems(
        ["147_4703"],
        ["146_4700"]
    ));
    assert!(!has_conflicting_camera_frame_stems(
        ["146_4700_web"],
        ["146_4700"]
    ));
}

#[test]
fn phase1_burst_guard_and_filtered_exclusion_from_phase2_are_preserved() {
    let (db, run) = setup_hot_db();
    db.upsert_scanned_batch(
        &[
            // RAW burst frames at identical timestamp+subsec, without serial/model so match is Low
            mk_item(
                "2026/raw/1M5A6387.CR3",
                MediaKind::Raw,
                "cr3",
                "h_raw_87",
                25_000_000,
                Some("2026-01-10T12:00:00"),
                Some("12"),
                None,
                None,
                Some(8192),
                Some(5464),
                None,
            ),
            mk_item(
                "2026/raw/1M5A6388.CR3",
                MediaKind::Raw,
                "cr3",
                "h_raw_88",
                25_000_000,
                Some("2026-01-10T12:00:00"),
                Some("12"),
                None,
                None,
                Some(8192),
                Some(5464),
                None,
            ),
            // Matching JPEG for frame 6388 (Medium via subsec+stem, filtered when min_confidence=High)
            mk_item(
                "2026/export/1M5A6388_web.jpg",
                MediaKind::Image,
                "jpeg",
                "h_jpg_88_web",
                1_500_000,
                Some("2026-01-10T12:00:00"),
                Some("12"),
                None,
                None,
                Some(2048),
                Some(1365),
                None,
            ),
            // Another JPEG for frame 6388 with full-size dimensions (would be j2j anchor if Phase 1 didn't claim it)
            mk_item(
                "2026/jpg/1M5A6388.jpg",
                MediaKind::Image,
                "jpeg",
                "h_jpg_88_full",
                6_000_000,
                Some("2026-01-10T12:00:00"),
                Some("12"),
                None,
                None,
                Some(8192),
                Some(5464),
                None,
            ),
            // Conflicting burst frame 6389 JPEG: must NOT link to 6387 or 6388
            mk_item(
                "2026/export/1M5A6389.jpg",
                MediaKind::Image,
                "jpeg",
                "h_jpg_89",
                2_000_000,
                Some("2026-01-10T12:00:00"),
                Some("12"),
                None,
                None,
                Some(2048),
                Some(1365),
                None,
            ),
        ],
        run,
    )
    .unwrap();

    // With min_confidence=High and include_jpeg_to_jpeg=true:
    // Both 6388 JPEGs match RAW 6388 in Phase 1 at Medium confidence -> filtered_by_confidence=2,
    // and remain in handled_ids so Phase 2 does NOT link 6388_web.jpg -> 6388.jpg.
    // Frame 6389 has conflicting DCF frame against both RAWs -> 0 compatible targets, 0 linked.
    let high_only = db
        .plan_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: true,
            min_confidence: DerivativeConfidence::High,
            include_jpeg_to_jpeg: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(high_only.linked_assets, 0);
    assert_eq!(high_only.filtered_by_confidence, 2);

    // At Medium confidence, both 6388 JPEGs link to 1M5A6388.CR3, while 6389 stays unlinked.
    let med = db
        .plan_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: true,
            min_confidence: DerivativeConfidence::Medium,
            include_jpeg_to_jpeg: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(med.linked_assets, 2);
    assert!(med
        .matches
        .iter()
        .all(|m| m.target_path == "2026/raw/1M5A6388.CR3"));
}

#[test]
fn jpeg_to_jpeg_and_video_to_video_ranking_and_duration_guards_hold() {
    let (db, run) = setup_hot_db();
    db.upsert_scanned_batch(
        &[
            // JPEG-to-JPEG pair: original vs smaller `/export/` copy
            mk_item(
                "2026/j2j/IMG_2001.jpg",
                MediaKind::Image,
                "jpeg",
                "h_j2j_orig",
                5_000_000,
                Some("2026-02-01T09:00:00"),
                Some("50"),
                Some("Canon EOS R5"),
                Some("9990001"),
                Some(6000),
                Some(4000),
                None,
            ),
            mk_item(
                "2026/export/IMG_2001_web.jpg",
                MediaKind::Image,
                "jpeg",
                "h_j2j_web",
                800_000,
                Some("2026-02-01T09:00:00"),
                Some("50"),
                Some("Canon EOS R5"),
                Some("9990001"),
                Some(1920),
                Some(1280),
                None,
            ),
            // Video-to-Video Priority 2 (same dir + stem, transcoded mp4 has stripped captured_at)
            mk_item(
                "2026/clip/MVI_3001.MOV",
                MediaKind::Video,
                "mov",
                "h_vid_mov",
                80_000_000,
                Some("2026-02-02T10:00:00"),
                None,
                Some("Canon EOS R5"),
                None,
                Some(3840),
                Some(2160),
                Some(10_000),
            ),
            mk_item(
                "2026/clip/MVI_3001.mp4",
                MediaKind::Video,
                "mp4",
                "h_vid_mp4",
                12_000_000,
                None,
                None,
                Some("Canon EOS R5"),
                None,
                Some(1920),
                Some(1080),
                Some(10_200),
            ),
            // Video with incompatible duration in same dir: must NOT link
            mk_item(
                "2026/clip/MVI_3001_short.mp4",
                MediaKind::Video,
                "mp4",
                "h_vid_short",
                3_000_000,
                None,
                None,
                Some("Canon EOS R5"),
                None,
                Some(1920),
                Some(1080),
                Some(3_000),
            ),
        ],
        run,
    )
    .unwrap();

    let report = db
        .plan_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: true,
            include_jpeg_to_jpeg: true,
            include_video_to_video: true,
            ..Default::default()
        })
        .unwrap();

    assert_eq!(report.linked_assets, 2);
    assert_eq!(report.scanned_video_assets, 3);
    assert!(report.matches.iter().any(|m| {
        m.derivative_path == "2026/export/IMG_2001_web.jpg"
            && m.target_path == "2026/j2j/IMG_2001.jpg"
            && m.match_reason == "jpeg_to_jpeg:timestamp+stem"
    }));
    assert!(report.matches.iter().any(|m| {
        m.derivative_path == "2026/clip/MVI_3001.mp4"
            && m.target_path == "2026/clip/MVI_3001.MOV"
            && m.match_reason == "video_to_video:same_dir+stem"
    }));
}

#[test]
fn link_derivatives_resolves_unique_thm_sidecars_for_avi_and_mov_and_preserves_dry_run_and_ambiguity()
{
    let (mut db, run) = setup_hot_db();
    let mk_thm = |rel_path: &str, hash: &str| {
        let mut item = mk_item(
            rel_path,
            MediaKind::Other,
            "thm",
            hash,
            40_000,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );
        item.role = FileRole::Sidecar;
        item
    };

    db.upsert_scanned_batch(
        &[
            // 1. AVI + derived MP4 + THM
            mk_item(
                "2026/avi_clip/MVI_4001.AVI",
                MediaKind::Video,
                "avi",
                "h_4001_avi",
                60_000_000,
                Some("2026-03-01T10:00:00"),
                None,
                Some("Canon EOS R5"),
                None,
                Some(1920),
                Some(1080),
                Some(10_000),
            ),
            mk_item(
                "2026/avi_clip/MVI_4001.mp4",
                MediaKind::Video,
                "mp4",
                "h_4001_mp4",
                12_000_000,
                None,
                None,
                Some("Canon EOS R5"),
                None,
                Some(1920),
                Some(1080),
                Some(10_100),
            ),
            mk_thm("2026/avi_clip/MVI_4001.THM", "h_4001_thm"),
            // 2. MOV + derived MP4 + THM
            mk_item(
                "2026/mov_clip/MVI_4002.MOV",
                MediaKind::Video,
                "mov",
                "h_4002_mov",
                80_000_000,
                Some("2026-03-02T10:00:00"),
                None,
                Some("Canon EOS R5"),
                None,
                Some(3840),
                Some(2160),
                Some(15_000),
            ),
            mk_item(
                "2026/mov_clip/MVI_4002.mp4",
                MediaKind::Video,
                "mp4",
                "h_4002_mp4",
                18_000_000,
                None,
                None,
                Some("Canon EOS R5"),
                None,
                Some(1920),
                Some(1080),
                Some(15_100),
            ),
            mk_thm("2026/mov_clip/MVI_4002.THM", "h_4002_thm"),
            // 3. Ambiguous: two incompatible originals remain in the same dir with same stem
            mk_item(
                "2026/ambig/MVI_4003.AVI",
                MediaKind::Video,
                "avi",
                "h_4003_avi",
                60_000_000,
                Some("2026-03-03T10:00:00"),
                None,
                Some("Canon EOS R5"),
                Some("SER-A"),
                Some(1920),
                Some(1080),
                Some(12_000),
            ),
            mk_item(
                "2026/ambig/MVI_4003.MOV",
                MediaKind::Video,
                "mov",
                "h_4003_mov",
                70_000_000,
                Some("2026-03-03T10:00:00"),
                None,
                Some("Canon EOS R5"),
                Some("SER-B"),
                Some(1920),
                Some(1080),
                Some(12_000),
            ),
            mk_item(
                "2026/ambig/MVI_4003.mp4",
                MediaKind::Video,
                "mp4",
                "h_4003_mp4",
                10_000_000,
                None,
                None,
                Some("Canon EOS R5"),
                None,
                Some(1920),
                Some(1080),
                Some(12_100),
            ),
            mk_thm("2026/ambig/MVI_4003.THM", "h_4003_thm"),
        ],
        run,
    )
    .unwrap();

    let file_row = |db: &Database, rel_path: &str| -> (Option<i64>, String, i64) {
        db.conn
            .query_row(
                "SELECT asset_id, role, content_id FROM files WHERE rel_path = ?1",
                [rel_path],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    let content_asset = |db: &Database, content_id: i64| -> Option<i64> {
        db.conn
            .query_row(
                "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
                [content_id],
                |r| r.get(0),
            )
            .ok()
    };

    // Simulate post-scan state: all three THM sidecars are ambiguous and stay unlinked.
    let initial = db.link_sidecar_files("ssd_hot").unwrap();
    assert_eq!(initial.linked, 0);
    for thm_path in [
        "2026/avi_clip/MVI_4001.THM",
        "2026/mov_clip/MVI_4002.THM",
        "2026/ambig/MVI_4003.THM",
    ] {
        let (aid, role, cid) = file_row(&db, thm_path);
        assert_eq!(role, "sidecar");
        assert!(aid.is_none(), "{thm_path} must start unlinked");
        assert!(content_asset(&db, cid).is_none());
    }

    // Dry-run must plan AVI/MOV links without mutating files or asset_contents.
    let dry = db
        .link_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: true,
            ..Default::default()
        })
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.linked_assets, 2);
    for thm_path in [
        "2026/avi_clip/MVI_4001.THM",
        "2026/mov_clip/MVI_4002.THM",
        "2026/ambig/MVI_4003.THM",
    ] {
        let (aid, _, cid) = file_row(&db, thm_path);
        assert!(aid.is_none(), "dry-run must not link {thm_path}");
        assert!(content_asset(&db, cid).is_none());
    }

    // Applying derivative links must immediately resolve THM sidecars whose parent became unique.
    let applied = db
        .link_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: false,
            ..Default::default()
        })
        .unwrap();
    assert!(!applied.dry_run);
    assert_eq!(applied.linked_assets, 2);

    // AVI group: AVI, MP4 (exported), THM (sidecar) share the same Asset + asset_contents row.
    let (avi_aid, avi_role, _) = file_row(&db, "2026/avi_clip/MVI_4001.AVI");
    let (avi_mp4_aid, avi_mp4_role, _) = file_row(&db, "2026/avi_clip/MVI_4001.mp4");
    let (avi_thm_aid, avi_thm_role, avi_thm_cid) = file_row(&db, "2026/avi_clip/MVI_4001.THM");
    let avi_aid = avi_aid.expect("AVI asset_id");
    assert_eq!(avi_role, "original");
    assert_eq!(avi_mp4_aid, Some(avi_aid));
    assert_eq!(avi_mp4_role, "exported");
    assert_eq!(avi_thm_aid, Some(avi_aid));
    assert_eq!(avi_thm_role, "sidecar");
    assert_eq!(content_asset(&db, avi_thm_cid), Some(avi_aid));

    // MOV group: MOV, MP4 (exported), THM (sidecar) share the same Asset + asset_contents row.
    let (mov_aid, mov_role, _) = file_row(&db, "2026/mov_clip/MVI_4002.MOV");
    let (mov_mp4_aid, mov_mp4_role, _) = file_row(&db, "2026/mov_clip/MVI_4002.mp4");
    let (mov_thm_aid, mov_thm_role, mov_thm_cid) = file_row(&db, "2026/mov_clip/MVI_4002.THM");
    let mov_aid = mov_aid.expect("MOV asset_id");
    assert_eq!(mov_role, "original");
    assert_eq!(mov_mp4_aid, Some(mov_aid));
    assert_eq!(mov_mp4_role, "exported");
    assert_eq!(mov_thm_aid, Some(mov_aid));
    assert_eq!(mov_thm_role, "sidecar");
    assert_eq!(content_asset(&db, mov_thm_cid), Some(mov_aid));

    // Ambiguous group: multiple originals remain, so THM must remain unlinked (Fail Closed).
    let (ambig_thm_aid, ambig_thm_role, ambig_thm_cid) = file_row(&db, "2026/ambig/MVI_4003.THM");
    assert_eq!(ambig_thm_role, "sidecar");
    assert!(ambig_thm_aid.is_none());
    assert!(content_asset(&db, ambig_thm_cid).is_none());
}
