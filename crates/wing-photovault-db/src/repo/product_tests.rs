use super::*;
use rusqlite::Connection;
use std::path::PathBuf;
use wing_photovault_core::model::{AccessMode, BackupMode, FileRole, MediaType, StorageTier};

#[test]
fn path_wildcards_and_regex_work_consistently_across_sql_and_rust() {
    // 1. Rust matcher unit assertions: wildcards (*, ?), leading-slash anchor, and regex
    assert!(matches_rel_path_filter(
        "2025/2025_05_04/1M5A4235-強化-NR.dng",
        None,
        Some("/2025/*.dng")
    ));
    assert!(!matches_rel_path_filter(
        "2025/2025_05_04/1M5A4235-強化-NR.dng.xmp",
        None,
        Some("/2025/*.dng")
    ));
    assert!(!matches_rel_path_filter(
        "old/2025/1M5A4235.dng",
        None,
        Some("/2025/*.dng")
    ));
    assert!(matches_rel_path_filter(
        "2011/2011_09_17/_MG_3822.CR2",
        None,
        Some("_MG_382?.cr2")
    ));
    assert!(matches_rel_path_filter(
        "2025/2025_05_04/1M5A4235.CR3",
        None,
        Some("/2025/*/")
    ));

    let re_ci = compile_path_regex(r"^2025/.*-強化-.*\.dng$").unwrap();
    assert!(matches_rel_path_filter_with_regex(
        "2025/2025_05_04/1M5A4235-強化-NR.DNG",
        None,
        None,
        Some(&re_ci)
    ));
    let re_cs = compile_path_regex(r"(?-i)\.CR3$").unwrap();
    assert!(matches_rel_path_filter_with_regex(
        "2025/2025_05_04/1M5A4235.CR3",
        None,
        None,
        Some(&re_cs)
    ));
    assert!(!matches_rel_path_filter_with_regex(
        "2025/2025_05_04/1M5A4235.cr3",
        None,
        None,
        Some(&re_cs)
    ));
    assert!(compile_path_regex("[unclosed").is_err());

    // 2. SQLite `find` with wildcard `--path` and `--path-regex` (REGEXP scalar function)
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let st = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from("I:/Pictures"),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some("pc-1".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&st, "h1", StorageStatus::Online).unwrap();

    let samples = [
        (
            "2025/2025_05_04/1M5A4235.CR3",
            "1M5A4235",
            ".cr3",
            "cr3",
            "h1",
        ),
        (
            "2025/2025_05_04/1M5A4235-強化-NR.dng",
            "1M5A4235-強化-NR",
            ".dng",
            "dng",
            "h2",
        ),
        (
            "2011/2011_09_17/_MG_3822.CR2",
            "_MG_3822",
            ".cr2",
            "cr2",
            "h3",
        ),
        (
            "2011/2011_09_17/_MG_3823.cr2",
            "_MG_3823",
            ".cr2",
            "cr2",
            "h4",
        ),
    ];
    let batch: Vec<UpsertFileInput> = samples
        .into_iter()
        .map(|(rel, stem, ext, fmt, hash)| UpsertFileInput {
            storage_id: "ssd_hot".to_string(),
            rel_path: rel.to_string(),
            file_name: rel.rsplit('/').next().unwrap().to_string(),
            file_stem: stem.to_string(),
            ext: ext.to_string(),
            byte_size: 1000,
            mtime_ns: 1_700_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: fmt.to_string(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.to_string(),
            partial_hash: None,
            metadata: None,
        })
        .collect();
    let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
    db.upsert_scanned_batch(&batch, run_id).unwrap();

    let wc = db
        .find(&FindFilter {
            path_contains: Some("/2025/*.dng".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(wc.len(), 1);
    assert_eq!(wc[0].rel_path, "2025/2025_05_04/1M5A4235-強化-NR.dng");

    let qmark = db
        .find(&FindFilter {
            path_contains: Some("_MG_382?.CR2".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(qmark.len(), 2);

    let rx_ci = db
        .find(&FindFilter {
            path_regex: Some(r"_MG_382[23]\.cr2$".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rx_ci.len(), 2);

    let rx_cs = db
        .find(&FindFilter {
            path_regex: Some(r"(?-i)_MG_382[23]\.CR2$".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rx_cs.len(), 1);
    assert_eq!(rx_cs[0].rel_path, "2011/2011_09_17/_MG_3822.CR2");

    // Invalid regex must fail closed
    assert!(db
        .find(&FindFilter {
            path_regex: Some("[invalid".into()),
            ..Default::default()
        })
        .is_err());
}

#[test]
fn links_retouched_jpegs_safely_with_fail_closed_guards() {
    let mut db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let hot = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from(r"G:\Photos"),
        media: MediaType::Ssd,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    let nas = StorageConfig {
        id: "nas_bak".into(),
        root: PathBuf::from(r"\\eagle\photos"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("eagle".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&hot, "h1", StorageStatus::Online)
        .unwrap();
    db.upsert_storage(&nas, "h1", StorageStatus::Offline)
        .unwrap();
    let run_h = db.start_scan_run("ssd_hot", "full").unwrap();
    let run_n = db.start_scan_run("nas_bak", "full").unwrap();

    #[allow(clippy::too_many_arguments)]
    let mk = |sid: &str,
              rel: &str,
              ext: &str,
              mk_kind: MediaKind,
              fmt: &str,
              role: FileRole,
              hash: &str,
              ts: &str,
              subsec: Option<&str>,
              cam: Option<&str>,
              serial: Option<&str>,
              w: Option<i64>,
              h: Option<i64>| UpsertFileInput {
        storage_id: sid.into(),
        rel_path: rel.into(),
        file_name: rel.rsplit('/').next().unwrap().into(),
        file_stem: rel
            .rsplit('/')
            .next()
            .unwrap()
            .rsplit_once('.')
            .unwrap()
            .0
            .into(),
        ext: ext.into(),
        byte_size: 2000,
        mtime_ns: 1,
        ctime_ns: None,
        media_kind: mk_kind,
        format: fmt.into(),
        role,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash.into(),
        partial_hash: None,
        metadata: Some(ExtractedMetadata {
            extractor: "native".into(),
            captured_at: Some(ts.into()),
            captured_subsec: subsec.map(String::from),
            camera_model: cam.map(String::from),
            camera_serial: serial.map(String::from),
            width: w,
            height: h,
            ..Default::default()
        }),
    };

    // Originals on NAS (offline backup!)
    db.upsert_scanned_batch(
        &[
            // 1. Single RAW shot with leading-zero serial
            mk(
                "nas_bak",
                "2025/2025_11_03/1M5A1060.CR3",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Backup,
                "h_raw1",
                "2025-11-03T10:00:01",
                Some("20"),
                Some("Canon EOS R5m2"),
                Some("0310112080"),
                Some(8192),
                Some(5464),
            ),
            // 2. Burst of 2 RAWs in the same second (different subsec)
            mk(
                "nas_bak",
                "2025/2025_11_03/1M5A1061.CR3",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Backup,
                "h_raw2a",
                "2025-11-03T10:00:05",
                Some("10"),
                Some("Canon EOS R5m2"),
                None,
                Some(8192),
                Some(5464),
            ),
            mk(
                "nas_bak",
                "2025/2025_11_03/1M5A1062.CR3",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Backup,
                "h_raw2b",
                "2025-11-03T10:00:05",
                Some("45"),
                Some("Canon EOS R5m2"),
                None,
                Some(8192),
                Some(5464),
            ),
            // 3. Old 2003 burst of 2 RAWs without subsec
            mk(
                "nas_bak",
                "2003/CRW_6525.CRW",
                ".crw",
                MediaKind::Raw,
                "crw",
                FileRole::Backup,
                "h_raw3a",
                "2003-12-07T14:15:06",
                None,
                Some("Canon EOS 10D"),
                None,
                None,
                None,
            ),
            mk(
                "nas_bak",
                "2003/CRW_6526.CRW",
                ".crw",
                MediaKind::Raw,
                "crw",
                FileRole::Backup,
                "h_raw3b",
                "2003-12-07T14:15:06",
                None,
                Some("Canon EOS 10D"),
                None,
                None,
                None,
            ),
            // 4. JPEG-only original (no RAW)
            mk(
                "nas_bak",
                "2004/IMG_9011.JPG",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Backup,
                "h_jpg_orig",
                "2004-11-12T21:27:45",
                None,
                Some("Canon EOS 20D"),
                None,
                Some(3504),
                Some(2336),
            ),
        ],
        run_n,
    )
    .unwrap();

    // Retouched JPEGs on Windows SSD Hot
    db.upsert_scanned_batch(
        &[
            // A. Lightroom export of 1M5A1060 with stripped leading zero in serial & suffix -Edit
            mk(
                "ssd_hot",
                "export/1M5A1060-Edit.jpg",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_exp1",
                "2025-11-03T10:00:01",
                Some("2"),
                Some("Canon EOS R5m2"),
                Some("310112080"),
                Some(4096),
                Some(2732),
            ),
            // B. EXIF-stripped (no camera/subsec) renamed wallpaper of 1M5A1060 -> timestamp_unique!
            mk(
                "ssd_hot",
                "wallpaper/blue_impulse_4k.jpg",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_exp1_wp",
                "2025-11-03T10:00:01",
                None,
                None,
                None,
                Some(3840),
                Some(2160),
            ),
            // C. Renamed burst export disambiguated by subsec='45' -> links to 1M5A1062!
            mk(
                "ssd_hot",
                "export/f15_afterburner.jpg",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_exp2b",
                "2025-11-03T10:00:05",
                Some("45"),
                Some("Canon EOS R5m2"),
                None,
                Some(2048),
                Some(1365),
            ),
            // D. Different camera at same second -> MUST NOT link!
            mk(
                "ssd_hot",
                "download/other_cam.jpg",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_other_cam",
                "2025-11-03T10:00:01",
                None,
                Some("NIKON D3"),
                None,
                Some(2000),
                Some(1333),
            ),
            // E. Different subsec at same second -> MUST NOT link!
            mk(
                "ssd_hot",
                "2025/2025_11_03/1M5A1099.JPG",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_diff_sub",
                "2025-11-03T10:00:01",
                Some("88"),
                Some("Canon EOS R5m2"),
                None,
                Some(8192),
                Some(5464),
            ),
            // F. Genuinely ambiguous 2003 burst wallpaper (no subsec, renamed) -> ambiguous_skipped!
            mk(
                "ssd_hot",
                "wallpaper/BlueImpuls_5.jpg",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_ambig",
                "2003-12-07T14:15:06",
                None,
                Some("Canon EOS 10D"),
                None,
                Some(1280),
                Some(1024),
            ),
            // G. JPEG-only retouched small copy -> links to 2004/IMG_9011.JPG!
            mk(
                "ssd_hot",
                "2004/retouched/IMG_9011_web.jpg",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_j2j",
                "2004-11-12T21:27:45",
                None,
                Some("Canon EOS 20D"),
                None,
                Some(1200),
                Some(800),
            ),
            // H. High-speed burst neighbor with identical timestamp+subsec but different DCF frame number
            // (1M5A1063.JPG vs 1M5A1060.CR3) -> MUST NOT link!
            mk(
                "ssd_hot",
                "2025/2025_11_03/1M5A1063.JPG",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_burst_neighbor",
                "2025-11-03T10:00:01",
                Some("20"),
                Some("Canon EOS R5m2"),
                Some("0310112080"),
                Some(8192),
                Some(5464),
            ),
        ],
        run_h,
    )
    .unwrap();

    let assets_before = db.status().unwrap().total_assets;

    // Dry-run must NOT mutate DB
    let dry = db
        .link_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(dry.linked_assets, 4); // A, B, C, G
    assert_eq!(dry.ambiguous_skipped, 1); // F
    assert_eq!(db.status().unwrap().total_assets, assets_before);

    // path_contains narrows candidate derivatives while still finding targets across all paths
    let first_path = dry.matches[0].derivative_path.clone();
    let filtered = db
        .link_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: true,
            path_contains: Some(first_path.to_ascii_uppercase()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(filtered.linked_assets, 1);
    assert_eq!(filtered.matches[0].derivative_path, first_path);

    // Committed journal history preserves the original derivative identity.
    let first_match = dry.matches[0].clone();
    let jid = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "g-deriv".into(),
            op_type: JournalOpType::Backup,
            state: JournalState::Committed,
            host_id: Some("h1".into()),
            asset_id: Some(first_match.derivative_asset_id),
            file_id: None,
            src_storage_id: Some("ssd_hot".into()),
            src_rel_path: Some(first_match.derivative_path.clone()),
            dst_storage_id: Some("nas_bak".into()),
            dst_rel_path: Some(first_match.derivative_path.clone()),
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        })
        .unwrap();

    // Apply
    let applied = db
        .link_derivative_jpegs(&DerivativeLinkOptions::default())
        .unwrap();
    assert_eq!(applied.linked_assets, 4);
    assert_eq!(applied.ambiguous_skipped, 1);
    assert_eq!(db.status().unwrap().total_assets, assets_before - 4);

    let jrow = db
        .list_journal_entries(&JournalFilter::default())
        .unwrap()
        .into_iter()
        .find(|r| r.id == jid)
        .unwrap();
    assert_eq!(jrow.asset_id, Some(first_match.derivative_asset_id));

    // Verify role='exported' query returns exactly the 4 linked derivatives
    let exported = db
        .find(&FindFilter {
            role: Some("exported".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(exported.len(), 4);

    // Verify 1M5A1060 Asset now holds CR3 + 1M5A1060-Edit.jpg + blue_impulse_4k.jpg
    let raw1 = db
        .find(&FindFilter {
            path_contains: Some("1M5A1060.CR3".into()),
            ..Default::default()
        })
        .unwrap();
    let raw1_aid = raw1[0].asset_id.unwrap();
    let asset_files = db
        .find(&FindFilter {
            asset_id: Some(raw1_aid),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(asset_files.len(), 3);
    assert!(asset_files
        .iter()
        .any(|f| f.rel_path == "export/1M5A1060-Edit.jpg" && f.role == "exported"));
    assert!(asset_files
        .iter()
        .any(|f| f.rel_path == "wallpaper/blue_impulse_4k.jpg" && f.role == "exported"));

    // Verify idempotency: running again links 0 new assets
    let second = db
        .link_derivative_jpegs(&DerivativeLinkOptions::default())
        .unwrap();
    assert_eq!(second.linked_assets, 0);
}

#[test]
fn links_lightroom_enhanced_dng_derivatives_and_preserves_native_dng() {
    let mut db = Database::open_in_memory().unwrap();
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

    let mk = |rel: &str, stem: &str, ext: &str, fmt: &str, hash: &str, cap: &str, sub: &str| {
        UpsertFileInput {
            storage_id: "ssd_hot".into(),
            rel_path: rel.into(),
            file_name: format!("{stem}.{ext}"),
            file_stem: stem.into(),
            ext: ext.into(),
            byte_size: 40_000_000,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "test".into(),
                captured_at: Some(cap.into()),
                captured_subsec: Some(sub.into()),
                camera_model: Some("Canon EOS R5".into()),
                ..Default::default()
            }),
        }
    };

    let r = db.start_scan_run("ssd_hot", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            // 1) Japanese Lightroom AI Denoise DNG (`-強化-NR`) alongside CR3 original
            mk(
                "2024/2024_12_08/100EOSR5/1M5A9604.CR3",
                "1M5A9604",
                "cr3",
                "cr3",
                "h_cr3_9604",
                "2024-12-08T10:11:12",
                "42",
            ),
            mk(
                "2024/2024_12_08/100EOSR5/1M5A9604-強化-NR.dng",
                "1M5A9604-強化-NR",
                "dng",
                "dng",
                "h_dng_9604_nr",
                "2024-12-08T10:11:12",
                "42",
            ),
            // 2) English Lightroom Super Resolution DNG (`-Enhanced-SR`) alongside CR3 original
            mk(
                "2024/2024_12_08/100EOSR5/1M5A9605.CR3",
                "1M5A9605",
                "cr3",
                "cr3",
                "h_cr3_9605",
                "2024-12-08T10:12:00",
                "15",
            ),
            mk(
                "2024/2024_12_08/100EOSR5/1M5A9605-Enhanced-SR.dng",
                "1M5A9605-Enhanced-SR",
                "dng",
                "dng",
                "h_dng_9605_sr",
                "2024-12-08T10:12:00",
                "15",
            ),
            // 3) Native camera DNG original + its Japanese Enhanced-NR DNG
            mk(
                "2024/2024_12_08/Leica/L1000001.DNG",
                "L1000001",
                "dng",
                "dng",
                "h_leica_orig",
                "2024-12-08T11:00:00",
                "01",
            ),
            mk(
                "2024/2024_12_08/Leica/L1000001-強化-NR.dng",
                "L1000001-強化-NR",
                "dng",
                "dng",
                "h_leica_nr",
                "2024-12-08T11:00:00",
                "01",
            ),
            // 4) Standalone native DNG with no other RAW -> must stay untouched original!
            mk(
                "2024/2024_12_08/Leica/L1000002.DNG",
                "L1000002",
                "dng",
                "dng",
                "h_leica_solo",
                "2024-12-08T11:05:00",
                "02",
            ),
        ],
        r,
    )
    .unwrap();

    // Leading-slash `--path /2024/` works identically in `derivatives` and `duplicates`
    assert!(matches_rel_path_filter(
        "2024/2024_12_08/a.dng",
        None,
        Some("/2024/")
    ));
    assert!(!matches_rel_path_filter(
        "old/2024/a.dng",
        None,
        Some("/2024/")
    ));
    assert!(matches_rel_path_filter(
        "old/2024/a.dng",
        None,
        Some("2024/")
    ));

    let report = db
        .link_derivative_jpegs(&DerivativeLinkOptions {
            path_contains: Some("/2024/".into()),
            dry_run: false,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(report.linked_assets, 3);
    assert!(report
        .matches
        .iter()
        .all(|m| m.confidence == DerivativeConfidence::High));
    assert!(report
        .matches
        .iter()
        .any(|m| m.derivative_path.ends_with("1M5A9604-強化-NR.dng")
            && m.target_path.ends_with("1M5A9604.CR3")));
    assert!(report
        .matches
        .iter()
        .any(|m| m.derivative_path.ends_with("1M5A9605-Enhanced-SR.dng")
            && m.target_path.ends_with("1M5A9605.CR3")));
    assert!(report
        .matches
        .iter()
        .any(|m| m.derivative_path.ends_with("L1000001-強化-NR.dng")
            && m.target_path.ends_with("L1000001.DNG")));

    // Standalone native DNG remains an independent original!
    let solo = db
        .find(&FindFilter {
            path_contains: Some("L1000002".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(solo.len(), 1);
    assert_eq!(solo[0].role, "original");
}

#[test]
fn computes_yearly_stats_and_chronological_gear_history_ignoring_malformed_dates() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("eagle", "Eagle NAS", "freebsd").unwrap();
    let nas = StorageConfig {
        id: "nas_backup_eagle".into(),
        root: PathBuf::from("/home/yoshi/Pictures"),
        media: MediaType::Hdd,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-eagle".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&nas, "eagle", StorageStatus::Online)
        .unwrap();
    let run1 = db.start_scan_run(&nas.id, "incremental").unwrap();

    let make = |rel: &str, hash: &str, dt: Option<&str>, cam: Option<&str>, lens: Option<&str>| {
        UpsertFileInput {
            storage_id: nas.id.clone(),
            rel_path: rel.into(),
            file_name: rel.into(),
            file_stem: rel.into(),
            ext: ".cr3".into(),
            byte_size: 1000,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: MediaKind::Raw,
            format: "cr3".into(),
            role: FileRole::Backup,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: dt.map(String::from),
                camera_model: cam.map(String::from),
                lens_model_raw: lens.map(String::from),
                lens_model: lens.map(String::from),
                ..Default::default()
            }),
        }
    };

    let items = vec![
        // 2004: EOS 10D (2 shots on 2 days)
        make(
            "2004/a.crw",
            "h1",
            Some("2004-05-06T09:00:00"),
            Some("Canon EOS 10D"),
            Some("EF100-400mm f/4.5-5.6L IS USM"),
        ),
        make(
            "2004/b.crw",
            "h2",
            Some("2004-09-19T12:00:00"),
            Some("Canon EOS 10D"),
            Some("EF100-400mm f/4.5-5.6L IS USM"),
        ),
        // 2025: EOS R5m2 (2 shots on 1 day + 1 shot on another day)
        make(
            "2025/c.cr3",
            "h3",
            Some("2025-01-10T08:00:00"),
            Some("Canon EOS R5m2"),
            Some("RF200-800mm F6.3-9 IS USM"),
        ),
        make(
            "2025/d.cr3",
            "h4",
            Some("2025-01-10T08:01:00"),
            Some("Canon EOS R5m2"),
            Some("RF200-800mm F6.3-9 IS USM"),
        ),
        make(
            "2025/e.cr3",
            "h5",
            Some("2025-11-20T15:00:00"),
            Some("Canon EOS R5m2"),
            Some("RF100-500mm F4.5-7.1 L IS USM"),
        ),
        // Malformed EXIF date 0000-00-00 on R5m2 must NOT pollute first_captured!
        make(
            "2025/bad.cr3",
            "h6",
            Some("0000-00-00T00:00:00"),
            Some("Canon EOS R5m2"),
            Some("RF200-800mm F6.3-9 IS USM"),
        ),
    ];
    db.upsert_scanned_batch(&items, run1).unwrap();

    let yearly = db.stats_by_year().unwrap();
    assert_eq!(yearly.len(), 3);
    assert_eq!(yearly[0].year, "2004");
    assert_eq!(yearly[0].assets, 2);
    assert_eq!(yearly[0].active_days, 2);
    assert_eq!(yearly[0].top_camera.as_deref(), Some("Canon EOS 10D"));

    assert_eq!(yearly[1].year, "2025");
    assert_eq!(yearly[1].assets, 3);
    assert_eq!(yearly[1].active_days, 2);
    assert_eq!(yearly[1].top_camera.as_deref(), Some("Canon EOS R5m2"));
    assert_eq!(
        yearly[1].top_lens.as_deref(),
        Some("RF200-800mm F6.3-9 IS USM")
    );

    assert_eq!(yearly[2].year, "(unknown)");
    assert_eq!(yearly[2].assets, 1);

    let gh = db.gear_history().unwrap();
    assert_eq!(gh.cameras.len(), 2);
    assert_eq!(gh.cameras[0].name, "Canon EOS 10D");
    assert_eq!(gh.cameras[0].first_captured.as_deref(), Some("2004-05-06"));
    assert_eq!(gh.cameras[0].last_captured.as_deref(), Some("2004-09-19"));
    assert_eq!(
        gh.cameras[0].top_partner.as_deref(),
        Some("EF100-400mm f/4.5-5.6L IS USM")
    );

    assert_eq!(gh.cameras[1].name, "Canon EOS R5m2");
    // Must ignore 0000-00-00 and start at 2025-01-10
    assert_eq!(gh.cameras[1].first_captured.as_deref(), Some("2025-01-10"));
    assert_eq!(gh.cameras[1].last_captured.as_deref(), Some("2025-11-20"));
    assert_eq!(gh.cameras[1].assets, 4);
    assert_eq!(gh.cameras[1].active_days, 2);
    assert_eq!(
        gh.cameras[1].top_partner.as_deref(),
        Some("RF200-800mm F6.3-9 IS USM")
    );

    assert_eq!(gh.lenses.len(), 3);
    assert_eq!(gh.lenses[0].name, "EF100-400mm f/4.5-5.6L IS USM");
    assert_eq!(gh.lenses[0].top_partner.as_deref(), Some("Canon EOS 10D"));
}

#[test]
fn find_duplicates_protects_backups_and_detects_managed_and_internal_duplicates() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc", "PC", "windows").unwrap();
    let hot = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from(r"G:\Photos"),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: Some("pc-nvme".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    let nas = StorageConfig {
        id: "nas_backup".into(),
        root: PathBuf::from(r"\\eagle\photos"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: Some("nas-eagle".into()),
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&hot, "pc", StorageStatus::Online)
        .unwrap();
    db.upsert_storage(&nas, "pc", StorageStatus::Online)
        .unwrap();
    let run_hot = db.start_scan_run(&hot.id, "incremental").unwrap();
    let run_nas = db.start_scan_run(&nas.id, "incremental").unwrap();

    let make = |sid: &str, rel: &str, hash: &str, size: u64, role: FileRole| UpsertFileInput {
        storage_id: sid.into(),
        rel_path: rel.into(),
        file_name: rel.rsplit('/').next().unwrap_or(rel).into(),
        file_stem: "IMG".into(),
        ext: if role == FileRole::Sidecar {
            ".xmp".into()
        } else {
            ".cr3".into()
        },
        byte_size: size,
        mtime_ns: 100,
        ctime_ns: None,
        media_kind: if role == FileRole::Sidecar {
            MediaKind::Other
        } else {
            MediaKind::Raw
        },
        format: if role == FileRole::Sidecar {
            "xmp".into()
        } else {
            "cr3".into()
        },
        role,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash.into(),
        partial_hash: None,
        metadata: None,
    };

    // 1) Intentional Hot + Backup pair (hash_backup_ok): MUST NEVER be flagged as duplicate
    // 2) Managed duplicate (hash_managed_dup): 2 copies on ssd_hot (50 MB each)
    // 3) Backup-internal duplicate (hash_nas_dup): 2 copies inside read-only nas_backup (20 MB each)
    // 4) Sidecar duplicate (hash_xmp_dup): excluded by default
    db.upsert_scanned_batch(
        &[
            make(
                "ssd_hot",
                "2026/IMG_OK.CR3",
                "hash_backup_ok",
                10_000,
                FileRole::Original,
            ),
            make(
                "ssd_hot",
                "2026/IMG_DUP.CR3",
                "hash_managed_dup",
                50_000,
                FileRole::Original,
            ),
            make(
                "ssd_hot",
                "2026/work/IMG_DUP_copy.CR3",
                "hash_managed_dup",
                50_000,
                FileRole::Original,
            ),
            make(
                "ssd_hot",
                "2026/a.xmp",
                "hash_xmp_dup",
                500,
                FileRole::Sidecar,
            ),
            make(
                "ssd_hot",
                "2026/b.xmp",
                "hash_xmp_dup",
                500,
                FileRole::Sidecar,
            ),
        ],
        run_hot,
    )
    .unwrap();
    db.upsert_scanned_batch(
        &[
            make(
                "nas_backup",
                "2026/IMG_OK.CR3",
                "hash_backup_ok",
                10_000,
                FileRole::Backup,
            ),
            make(
                "nas_backup",
                "2012/A.CR3",
                "hash_nas_dup",
                20_000,
                FileRole::Backup,
            ),
            make(
                "nas_backup",
                "2012/A_1.CR3",
                "hash_nas_dup",
                20_000,
                FileRole::Backup,
            ),
        ],
        run_nas,
    )
    .unwrap();

    // Default: only actionable managed duplicate (hash_managed_dup) is returned
    let default_rep = db.find_duplicates(&DuplicateFilter::default()).unwrap();
    assert_eq!(default_rep.total_groups, 1);
    assert_eq!(default_rep.actionable_groups, 1);
    assert_eq!(default_rep.protected_only_groups, 0);
    assert_eq!(default_rep.reclaimable_bytes, 50_000);
    assert_eq!(default_rep.groups[0].hash_hex, "hash_managed_dup");
    assert_eq!(default_rep.groups[0].files[0].recommendation, "keep");
    assert_eq!(default_rep.groups[0].files[0].rel_path, "2026/IMG_DUP.CR3");
    assert_eq!(default_rep.groups[0].files[1].recommendation, "duplicate");

    // include_backups = true: ALSO shows backup-internal dup as protected (reclaimable_bytes unchanged!),
    // and STILL never flags intentional Hot + Backup pair (hash_backup_ok).
    let with_bak = db
        .find_duplicates(&DuplicateFilter {
            include_backups: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(with_bak.total_groups, 2);
    assert_eq!(with_bak.actionable_groups, 1);
    assert_eq!(with_bak.protected_only_groups, 1);
    assert_eq!(with_bak.reclaimable_bytes, 50_000);
    assert_eq!(with_bak.total_redundant_bytes, 70_000);
    let nas_grp = with_bak
        .groups
        .iter()
        .find(|g| g.hash_hex == "hash_nas_dup")
        .unwrap();
    assert_eq!(nas_grp.reclaimable_bytes, 0);
    assert!(nas_grp
        .files
        .iter()
        .all(|f| f.protected && f.recommendation == "protected"));
    assert!(!with_bak
        .groups
        .iter()
        .any(|g| g.hash_hex == "hash_backup_ok"));

    // include_sidecars = true picks up sidecar dup as well
    let with_sidecar = db
        .find_duplicates(&DuplicateFilter {
            include_sidecars: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(with_sidecar.total_groups, 2);
}

#[test]
fn focal_distribution_computes_35mm_equivalent_for_non_full_frame_cameras() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("h1", "Host", "windows").unwrap();
    let st = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from(r"G:\Photos"),
        media: MediaType::Ssd,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&st, "h1", StorageStatus::Online).unwrap();
    let run = db.start_scan_run("ssd_hot", "full").unwrap();

    let mk_cam =
        |name: &str, hash: &str, cam: &str, focal: f64, f35: Option<f64>| UpsertFileInput {
            storage_id: "ssd_hot".into(),
            rel_path: format!("2025/{name}"),
            file_name: name.into(),
            file_stem: name.trim_end_matches(".JPG").into(),
            ext: ".jpg".into(),
            byte_size: 1000,
            mtime_ns: 1,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: hash.into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native".into(),
                captured_at: Some("2025-11-03T10:00:00".into()),
                camera_model: Some(cam.into()),
                focal_length_mm: Some(focal),
                focal_length_35mm: f35,
                ..Default::default()
            }),
        };

    db.upsert_scanned_batch(
        &[
            // Canon APS-C 1.6x: 500mm -> 800mm eq (no EXIF 35mm)
            mk_cam("A1.JPG", "h1", "Canon EOS R7", 500.0, None),
            // Canon APS-C 1.6x: 800mm -> 1280mm eq (bucket > 1200mm)
            mk_cam("A2.JPG", "h2", "Canon EOS R7", 800.0, None),
            // Canon Full Frame 1.0x: 500mm -> 500mm eq
            mk_cam("A3.JPG", "h3", "Canon EOS R5m2", 500.0, None),
            // Compact with EXIF 35mm: 55.2mm -> 420mm eq
            mk_cam("A4.JPG", "h4", "DMC-FZ1", 55.2, Some(420.0)),
            // Unknown camera without EXIF 35mm -> unresolved by default
            mk_cam("A5.JPG", "h5", "MysteryCam X1", 10.0, None),
        ],
        run,
    )
    .unwrap();

    let dist = db.focal_distribution(&StatsFilter::default()).unwrap();
    assert_eq!(dist.total_with_focal, 5);
    let eq = dist.equiv_35mm.as_ref().unwrap();
    assert_eq!(eq.resolved_count, 4);
    assert_eq!(eq.converted_non_ff_count, 3); // 2 R7 + 1 DMC-FZ1
    assert_eq!(eq.exif_35mm_count, 1);
    assert_eq!(eq.crop_calculated_count, 3);
    assert_eq!(eq.unresolved_count, 1);
    assert_eq!(eq.unresolved_cameras, vec!["MysteryCam X1".to_string()]);
    assert_eq!(eq.min_mm, Some(420.0));
    assert_eq!(eq.max_mm, Some(1280.0));
    assert!(eq
        .buckets
        .iter()
        .any(|b| b.label == "> 1200mm" && b.count == 1));
    assert!(eq
        .buckets
        .iter()
        .any(|b| b.label == "601-800mm" && b.count == 1));
    assert!(eq
        .applied_crop_factors
        .iter()
        .any(|c| c.camera == "Canon EOS R7" && (c.crop_factor - 1.6).abs() < 0.01 && c.count == 2));

    // With custom crop factor override for MysteryCam X1 (3.5x -> 35mm eq)
    let mut custom = HashMap::new();
    custom.insert("MysteryCam X1".to_string(), 3.5);
    let dist2 = db
        .focal_distribution_with_crops(&StatsFilter::default(), &custom)
        .unwrap();
    let eq2 = dist2.equiv_35mm.as_ref().unwrap();
    assert_eq!(eq2.resolved_count, 5);
    assert_eq!(eq2.unresolved_count, 0);
    assert_eq!(eq2.min_mm, Some(35.0));
}

#[test]
fn keyset_pagination_traverses_ties_and_nulls_without_duplicates_or_gaps() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc", "PC", "windows").unwrap();
    let st = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from(r"G:\Photos"),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&st, "pc", StorageStatus::Online).unwrap();
    let run1 = db.start_scan_run(&st.id, "incremental").unwrap();

    let make = |rel: &str, hash: &str, dt: Option<&str>| UpsertFileInput {
        storage_id: st.id.clone(),
        rel_path: rel.into(),
        file_name: rel.into(),
        file_stem: rel.into(),
        ext: ".jpg".into(),
        byte_size: 100,
        mtime_ns: 100,
        ctime_ns: None,
        media_kind: MediaKind::Image,
        format: "jpeg".into(),
        role: FileRole::Original,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash.into(),
        partial_hash: None,
        metadata: dt.map(|d| ExtractedMetadata {
            extractor: "native".into(),
            captured_at: Some(d.into()),
            ..Default::default()
        }),
    };

    // 5 files: 2 burst ties at 2026-11-24, 1 older at 2025-01-01, 2 NULL timestamps
    let items = vec![
        make("burst_a.jpg", "h1", Some("2026-11-24T10:00:00")),
        make("burst_b.jpg", "h2", Some("2026-11-24T10:00:00")),
        make("older.jpg", "h3", Some("2025-01-01T08:00:00")),
        make("null_a.jpg", "h4", None),
        make("null_b.jpg", "h5", None),
    ];
    db.upsert_scanned_batch(&items, run1).unwrap();

    let mut collected = Vec::new();
    let mut cursor: Option<FindCursor> = None;
    let mut pages = 0;

    loop {
        let page = db
            .find_page(&FindFilter {
                limit: Some(2),
                cursor: cursor.clone(),
                ..Default::default()
            })
            .unwrap();
        pages += 1;
        collected.extend(page.items.into_iter().map(|r| r.rel_path));
        if !page.has_more {
            assert!(page.next_cursor.is_none());
            break;
        }
        let raw_cursor = page.next_cursor.expect("has_more must return next_cursor");
        cursor = Some(FindCursor::decode(&raw_cursor).unwrap());
    }

    assert_eq!(pages, 3);
    assert_eq!(
        collected,
        vec![
            "burst_a.jpg",
            "burst_b.jpg",
            "older.jpg",
            "null_a.jpg",
            "null_b.jpg"
        ]
    );

    // Fail Closed cursor decoding validation
    assert!(FindCursor::decode("invalid").is_err());
    assert!(FindCursor::decode("v1:0:2026-11-24").is_err());
    assert!(FindCursor::decode("v1:-5:2026-11-24").is_err());
    assert!(FindCursor::decode("v1:1:bad\nctrl").is_err());
}

#[test]
fn find_filters_by_focal_iso_aperture_path_asset_unbacked_and_resolves_companions() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("pc", "PC", "windows").unwrap();
    let hot = StorageConfig {
        id: "ssd_hot".into(),
        root: PathBuf::from(r"G:\Photos"),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    let nas = StorageConfig {
        id: "nas_bak".into(),
        root: PathBuf::from(r"\\eagle\photos"),
        media: MediaType::Nas,
        tier: StorageTier::Backup,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::External,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&hot, "pc", StorageStatus::Online)
        .unwrap();
    db.upsert_storage(&nas, "pc", StorageStatus::Online)
        .unwrap();
    let run_h = db.start_scan_run(&hot.id, "incremental").unwrap();
    let run_n = db.start_scan_run(&nas.id, "incremental").unwrap();

    let mk = |sid: &str,
              rel: &str,
              ext: &str,
              kind: MediaKind,
              fmt: &str,
              role: FileRole,
              hash: &str,
              fl: Option<f64>,
              fnum: Option<f64>,
              iso: Option<i64>| UpsertFileInput {
        storage_id: sid.into(),
        rel_path: rel.into(),
        file_name: rel.rsplit('/').next().unwrap().into(),
        file_stem: rel
            .rsplit('/')
            .next()
            .unwrap()
            .split('.')
            .next()
            .unwrap()
            .into(),
        ext: ext.into(),
        byte_size: 1024,
        mtime_ns: 100,
        ctime_ns: None,
        media_kind: kind,
        format: fmt.into(),
        role,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash.into(),
        partial_hash: None,
        metadata: if role == FileRole::Sidecar {
            None
        } else {
            Some(ExtractedMetadata {
                extractor: "native-cr3".into(),
                captured_at: Some("2025-11-03T10:00:00".into()),
                camera_model: Some("Canon EOS R5m2".into()),
                lens_model: Some("RF200-800mm F6.3-9 IS USM".into()),
                focal_length_mm: fl,
                f_number: fnum,
                iso,
                ..Default::default()
            })
        },
    };

    db.upsert_scanned_batch(
        &[
            mk(
                "ssd_hot",
                "2025/2025_11_03/IMG_1.CR3",
                ".cr3",
                MediaKind::Raw,
                "cr3",
                FileRole::Original,
                "h_cr3",
                Some(800.0),
                Some(9.0),
                Some(6400),
            ),
            mk(
                "ssd_hot",
                "2025/2025_11_03/IMG_1.JPG",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_jpg",
                Some(800.0),
                Some(9.0),
                Some(6400),
            ),
            mk(
                "ssd_hot",
                "2025/2025_11_03/IMG_1.xmp",
                ".xmp",
                MediaKind::Other,
                "xmp",
                FileRole::Sidecar,
                "h_xmp",
                None,
                None,
                None,
            ),
            mk(
                "ssd_hot",
                "2025/2025_11_03/IMG_2.JPG",
                ".jpg",
                MediaKind::Image,
                "jpeg",
                FileRole::Original,
                "h_wide",
                Some(35.0),
                Some(1.8),
                Some(100),
            ),
        ],
        run_h,
    )
    .unwrap();
    // Back up only IMG_1.CR3 to NAS; IMG_1.JPG and IMG_2.JPG remain unbacked
    db.upsert_scanned_batch(
        &[mk(
            "nas_bak",
            "2025/2025_11_03/IMG_1.CR3",
            ".cr3",
            MediaKind::Raw,
            "cr3",
            FileRole::Backup,
            "h_cr3",
            Some(800.0),
            Some(9.0),
            Some(6400),
        )],
        run_n,
    )
    .unwrap();
    db.pair_raw_jpeg_assets("ssd_hot").unwrap();
    db.link_sidecar_files("ssd_hot").unwrap();
    // Filter by focal >= 500, iso >= 3200, format = jpeg -> matches only IMG_1.JPG
    let matched = db
        .find(&FindFilter {
            format: Some("jpeg".into()),
            min_focal_mm: Some(500.0),
            min_iso: Some(3200),
            path_contains: Some("2025_11_03".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].rel_path, "2025/2025_11_03/IMG_1.JPG");

    // Resolve companions for IMG_1.JPG -> pulls CR3 (hot + nas), JPG (hot), and XMP sidecar!
    let comps = db.resolve_copy_candidates(&matched, true).unwrap();
    assert!(comps
        .iter()
        .any(|c| c.rel_path.ends_with("IMG_1.CR3") && c.storage_id == "ssd_hot"));
    assert!(comps.iter().any(|c| c.rel_path.ends_with("IMG_1.JPG")));
    assert!(comps
        .iter()
        .any(|c| c.rel_path.ends_with("IMG_1.xmp") && c.role == "sidecar"));

    // Unbacked filter excludes IMG_1.CR3 (backed up) and returns unbacked files
    let unbacked = db
        .find(&FindFilter {
            unbacked_only: true,
            ..Default::default()
        })
        .unwrap();
    assert!(!unbacked.iter().any(|r| r.rel_path.ends_with("IMG_1.CR3")));
    assert!(unbacked.iter().any(|r| r.rel_path.ends_with("IMG_2.JPG")));

    // `--on` / `--not-on` storage presence filters
    let on_nas = db
        .find(&FindFilter {
            storage_id: Some("ssd_hot".into()),
            on_storages: vec!["nas_bak".into()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(on_nas.len(), 1);
    assert_eq!(on_nas[0].rel_path, "2025/2025_11_03/IMG_1.CR3");

    let not_on_nas = db
        .find(&FindFilter {
            storage_id: Some("ssd_hot".into()),
            not_on_storages: vec!["nas_bak".into()],
            ..Default::default()
        })
        .unwrap();
    assert!(!not_on_nas.iter().any(|r| r.rel_path.ends_with("IMG_1.CR3")));
    assert!(not_on_nas.iter().any(|r| r.rel_path.ends_with("IMG_1.JPG")));
    assert!(not_on_nas.iter().any(|r| r.rel_path.ends_with("IMG_2.JPG")));

    // `--path /2025/` with leading slash anchors to root-relative prefix cleanly
    let leading_slash = db
        .find(&FindFilter {
            path_contains: Some("/2025/".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!leading_slash.is_empty());

    // `--added-since` / `--updated-since` filters
    let recent_added = db
        .find(&FindFilter {
            added_since: Some("2000-01-01T00:00:00+00:00".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!recent_added.is_empty());
    let future_added = db
        .find(&FindFilter {
            added_since: Some("2199-01-01T00:00:00+00:00".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(future_added.is_empty());
    let future_updated = db
        .find(&FindFilter {
            updated_since: Some("2199-01-01T00:00:00+00:00".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(future_updated.is_empty());

    // `--file-id` exact match filter
    let fid_target = recent_added[0].file_id;
    let by_fid = db
        .find(&FindFilter {
            file_id: Some(fid_target),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(by_fid.len(), 1);
    assert_eq!(by_fid[0].file_id, fid_target);

    // Wide aperture filter (max_f_number = 2.0)
    let wide = db
        .find(&FindFilter {
            max_f_number: Some(2.0),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(wide.len(), 1);
    assert_eq!(wide[0].rel_path, "2025/2025_11_03/IMG_2.JPG");

    // Filtered stats & focal distribution
    let f_filter = StatsFilter {
        year: Some("2025".into()),
        camera: Some("R5m2".into()),
        ..Default::default()
    };
    let f_stats = db.stats_filtered(&f_filter).unwrap();
    assert_eq!(f_stats.total_assets, 2);

    let f_dist = db.focal_distribution(&f_filter).unwrap();
    assert_eq!(f_dist.total_with_focal, 2);
    assert_eq!(f_dist.min_mm, Some(35.0));
    assert_eq!(f_dist.max_mm, Some(800.0));
    assert!(f_dist
        .buckets
        .iter()
        .any(|b| b.label == "601-800mm" && b.count == 1));
    assert!(f_dist
        .buckets
        .iter()
        .any(|b| b.label == "24-35mm" && b.count == 1));
    assert!(f_dist
        .top_exact_mm
        .iter()
        .any(|e| e.focal_mm == 800 && e.count == 1));
    // Full-frame R5m2 has 0 non-FF conversions
    let eq = f_dist.equiv_35mm.as_ref().unwrap();
    assert_eq!(eq.resolved_count, 2);
    assert_eq!(eq.converted_non_ff_count, 0);
    assert_eq!(eq.unresolved_count, 0);
}

#[test]
fn pairing_preserves_all_files_and_contents_across_reruns() {
    let db = Database::open_in_memory().unwrap();
    db.upsert_host("main-pc", "Main PC", "windows").unwrap();
    let hot = StorageConfig {
        id: "ssd_hot_g".into(),
        root: PathBuf::from(r"G:\Photos"),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_storage(&hot, "main-pc", StorageStatus::Online)
        .unwrap();
    let run1 = db.start_scan_run(&hot.id, "incremental").unwrap();

    let make_item = |rel_path: &str,
                     stem: &str,
                     ext: &str,
                     kind: MediaKind,
                     fmt: &str,
                     hash: &str,
                     dt: Option<&str>,
                     cam: Option<&str>,
                     lens: Option<&str>| UpsertFileInput {
        storage_id: hot.id.clone(),
        rel_path: rel_path.into(),
        file_name: format!("{stem}{ext}"),
        file_stem: stem.into(),
        ext: ext.into(),
        byte_size: 1000,
        mtime_ns: 1000,
        ctime_ns: None,
        media_kind: kind,
        format: fmt.into(),
        role: FileRole::Original,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: hash.into(),
        partial_hash: None,
        metadata: dt.map(|d| ExtractedMetadata {
            extractor: "native".into(),
            captured_at: Some(d.into()),
            camera_model: cam.map(String::from),
            lens_model: lens.map(String::from),
            ..Default::default()
        }),
    };

    let items = vec![
        // Pair 1: same directory (CR3 missing lens, JPG has lens -> backfill)
        make_item(
            "2026/2026_11_22/1M5A1060.CR3",
            "1M5A1060",
            ".cr3",
            MediaKind::Raw,
            "cr3",
            "h1",
            Some("2026-11-22T11:58:45"),
            Some("Canon EOS R5m2"),
            None,
        ),
        make_item(
            "2026/2026_11_22/1M5A1060.JPG",
            "1M5A1060",
            ".jpg",
            MediaKind::Image,
            "jpeg",
            "h2",
            Some("2026-11-22T11:58:45"),
            Some("Canon EOS R5m2"),
            Some("RF200-800mm F6.3-9 IS USM"),
        ),
        // Pair 2: legacy sibling RAW/ and JPEG/ directories
        make_item(
            "2015/08_10/RAW/IMG_0002.CR2",
            "IMG_0002",
            ".cr2",
            MediaKind::Raw,
            "cr2",
            "h3",
            Some("2015-08-10T09:00:00"),
            Some("Canon EOS 7D Mark II"),
            Some("EF100-400mm"),
        ),
        make_item(
            "2015/08_10/JPEG/IMG_0002.JPG",
            "IMG_0002",
            ".jpg",
            MediaKind::Image,
            "jpeg",
            "h4",
            Some("2015-08-10T09:00:00"),
            Some("Canon EOS 7D Mark II"),
            Some("EF100-400mm"),
        ),
        // Same stem, different camera models.
        make_item(
            "2026/2026_11_22/IMG_9999.CR3",
            "IMG_9999",
            ".cr3",
            MediaKind::Raw,
            "cr3",
            "h5",
            Some("2026-11-22T12:00:00"),
            Some("Canon EOS R5"),
            None,
        ),
        make_item(
            "2026/2026_11_22/IMG_9999.JPG",
            "IMG_9999",
            ".jpg",
            MediaKind::Image,
            "jpeg",
            "h6",
            Some("2026-11-22T12:00:00"),
            Some("Canon EOS R6"),
            None,
        ),
        // Same stem, missing EXIF date on CRW.
        make_item(
            "2004/2004_05_01/CRW_0010.CRW",
            "CRW_0010",
            ".crw",
            MediaKind::Raw,
            "crw",
            "h7",
            None,
            None,
            None,
        ),
        make_item(
            "2004/2004_05_01/CRW_0010.JPG",
            "CRW_0010",
            ".jpg",
            MediaKind::Image,
            "jpeg",
            "h8",
            Some("2004-05-01T10:00:00"),
            Some("Canon EOS 10D"),
            None,
        ),
    ];

    db.upsert_scanned_batch(&items, run1).unwrap();

    let before = db.stats().unwrap();
    let report = db.pair_raw_jpeg_assets(&hot.id).unwrap();
    let after = db.stats().unwrap();
    assert_eq!(after.total_present_files, 8);
    assert_eq!(after.total_contents, 8);
    assert!(report.pairs_merged > 0);
    assert_eq!(
        before.total_assets - after.total_assets,
        report.pairs_merged as i64
    );
    let rows = db
        .find(&FindFilter {
            path_contains: Some("1M5A1060".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].asset_id.is_some());
    assert_eq!(rows[0].asset_id, rows[1].asset_id);
    assert_eq!(db.pair_raw_jpeg_assets(&hot.id).unwrap().pairs_merged, 0);
}

#[test]
fn directory_like_pattern_matches_literal_special_characters() {
    let conn = Connection::open_in_memory().unwrap();
    let matches = |prefix: &str, path: &str| {
        conn.query_row(
            r"SELECT ?1 LIKE ?2 ESCAPE '\'",
            params![path, escape_like_prefix_dir(prefix)],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    let prefix = normalize_path_prefix(r"photos\100%_raw");
    assert!(matches(&prefix, "photos/100%_raw/a.jpg"));
    assert!(!matches(&prefix, "photos/1000_raw/a.jpg"));
    assert!(!matches(&prefix, "photos/100%Xraw/a.jpg"));
    assert!(!matches(&prefix, "photos/100%_raw2/a.jpg"));
    assert!(matches(r"a\b", r"a\b/file"));
    assert!(!matches(r"a\b", "ab/file"));
}
