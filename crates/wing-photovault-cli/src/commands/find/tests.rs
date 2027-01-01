use super::*;
use std::collections::HashMap;

use crate::cli::FindArgs;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::diagnose::FileHealthVerdict;
use wing_photovault_core::model::{
    AccessMode, BackupMode, ExtractedMetadata, FileRole, HashAlgorithm, MediaKind, MediaType,
    StorageStatus, StorageTier,
};
use wing_photovault_db::{
    CopyCandidateRow, Database, FindFilter, FindRow, ScanRunSummary, UpsertFileInput,
};

fn default_find_args() -> FindArgs {
    FindArgs {
        target: None,
        ext: None,
        camera: None,
        lens: None,
        year: None,
        since: None,
        until: None,
        min_focal: None,
        max_focal: None,
        min_iso: None,
        max_iso: None,
        min_f: None,
        max_f: None,
        path: None,
        path_regex: None,
        asset_id: None,
        file_id: None,
        role: None,
        presence: "present".into(),
        unbacked: false,
        on_storages: vec![],
        not_on_storages: vec![],
        added_since: None,
        updated_since: None,
        limit: 100,
        cursor: None,
        page_info: false,
        details: false,
        diagnose: false,
        full_path: false,
        copy_to: None,
        with_companions: false,
        flat: false,
        unique_names: false,
        name_prefix: None,
        dry_run: false,
    }
}

#[test]
fn find_request_from_cli_args_parses_dates_cursor_and_rejects_invalid_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");

    // 1. Year expands to full year range; name_prefix implies unique_names; limit 0 -> None
    let mut args = default_find_args();
    args.year = Some(2025);
    args.limit = 0;
    args.name_prefix = Some("WORK".into());
    let req = FindRequest::from_cli_args(&cfg_path, args, true).unwrap();
    assert_eq!(req.filter.from_date.as_deref(), Some("2025-01-01T00:00:00"));
    assert_eq!(req.filter.to_date.as_deref(), Some("2025-12-31T23:59:59"));
    assert_eq!(req.filter.limit, None);
    assert!(req.exec.unique_names);
    assert!(req.exec.quiet);

    // 2. Reversed date range is rejected
    let mut bad_dates = default_find_args();
    bad_dates.since = Some("2025-12-31".into());
    bad_dates.until = Some("2025-01-01".into());
    assert!(FindRequest::from_cli_args(&cfg_path, bad_dates, false).is_err());

    // 3. Invalid cursor is rejected
    let mut bad_cursor = default_find_args();
    bad_cursor.cursor = Some("not-a-valid-cursor".into());
    let err = FindRequest::from_cli_args(&cfg_path, bad_cursor, false)
        .err()
        .unwrap();
    assert!(err.to_string().contains("invalid --cursor"));

    // 4. --copy-to with non-present presence is rejected
    let mut copy_missing = default_find_args();
    copy_missing.presence = "missing".into();
    copy_missing.copy_to = Some(dir.path().join("out"));
    let req_missing = FindRequest::from_cli_args(&cfg_path, copy_missing, false).unwrap();
    assert!(request::validate_copy_to_presence(&req_missing.filter, &req_missing.exec).is_err());
}

#[test]
fn find_paging_across_boundaries_has_no_duplicates_or_omissions_and_handles_empty() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("hot");
    std::fs::create_dir_all(&root).unwrap();
    let db_path = dir.path().join("find_paging.db");
    let db = Database::create_new(&db_path).unwrap();

    let st = StorageConfig {
        id: "hot".into(),
        root: root.clone(),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        priority: Some(10),
        io_workers: Some(1),
        io_group: None,
        access_mode: AccessMode::Managed,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        exclude_paths: vec![],
        remote_scan: None,
    };
    db.upsert_host("host1", "host1", "windows").unwrap();
    db.upsert_storage(&st, "host1", StorageStatus::Online).unwrap();
    let run_id = db.start_scan_run("hot", "full").unwrap();

    // 5 files: 2 sharing identical captured_at (tie-breaker), 2 distinct dates, 1 null captured_at
    let specs = [
        ("2025/a.jpg", "a", "h1", Some("2025-05-01 12:00:00"), Some("Canon EOS R5")),
        ("2025/b.jpg", "b", "h2", Some("2025-05-01 12:00:00"), Some("Canon EOS R5")),
        ("2025/c.jpg", "c", "h3", Some("2025-04-01 09:00:00"), Some("Canon EOS R7")),
        ("2025/d.jpg", "d", "h4", Some("2025-06-01 18:30:00"), Some("Canon EOS R5")),
        ("2025/e.jpg", "e", "h5", None, Some("Canon EOS R5")),
    ];
    let batch: Vec<UpsertFileInput> = specs
        .iter()
        .enumerate()
        .map(|(idx, (rel, stem, hash, cap, cam))| UpsertFileInput {
            storage_id: "hot".into(),
            rel_path: (*rel).into(),
            file_name: format!("{stem}.jpg"),
            file_stem: (*stem).into(),
            ext: "jpg".into(),
            byte_size: 1000 + idx as u64,
            mtime_ns: 1_748_736_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "JPEG".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: (*hash).into(),
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "native".into(),
                camera_model: cam.map(str::to_string),
                captured_at: cap.map(str::to_string),
                width: Some(4000),
                height: Some(3000),
                iso: Some(100),
                f_number: Some(2.8),
                focal_length_mm: Some(50.0),
                shutter_speed_str: Some("1/500".into()),
                ..Default::default()
            }),
        })
        .collect();
    db.upsert_scanned_batch(&batch, run_id).unwrap();
    db.finish_scan_run(
        &ScanRunSummary {
            scan_run_id: run_id,
            storage_id: "hot".into(),
            mode: "full".into(),
            status: "completed".into(),
            files_scanned: 5,
            files_added: 5,
            ..Default::default()
        },
        None,
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.storages.push(st);
    let storage_roots = enrich::build_storage_roots(&cfg);

    // Baseline full scan (no limit)
    let all_filter = FindFilter {
        presence: Some("present".into()),
        ..Default::default()
    };
    let all_page = db.find_page(&all_filter).unwrap();
    let expected_ids: Vec<i64> = all_page.items.iter().map(|r| r.file_id).collect();
    assert_eq!(expected_ids.len(), 5);

    // Paginate with limit = 2 via advance_cursor_page and confirm exact order, no duplicates, no gaps
    let mut paged_filter = FindFilter {
        presence: Some("present".into()),
        limit: Some(2),
        ..Default::default()
    };
    let mut page = db.find_page(&paged_filter).unwrap();
    enrich::enrich_find_rows(&mut page.items, &storage_roots, &cfg.stats.camera_crop_factors);
    let mut collected_ids: Vec<i64> = Vec::new();
    let mut pages_seen = 0usize;
    loop {
        pages_seen += 1;
        for row in &page.items {
            assert!(row.full_path.is_some());
            collected_ids.push(row.file_id);
        }
        if let Some(next) = page.next_cursor.as_deref() {
            assert!(page.has_more);
            page = advance_cursor_page(
                &db,
                &mut paged_filter,
                next,
                &storage_roots,
                &cfg.stats.camera_crop_factors,
            )
            .unwrap()
            .expect("valid cursor should produce next page");
        } else {
            assert!(!page.has_more);
            break;
        }
    }
    assert_eq!(pages_seen, 3);
    assert_eq!(collected_ids, expected_ids);

    // Empty result check
    let empty_filter = FindFilter {
        camera: Some("NonExistentCamera".into()),
        presence: Some("present".into()),
        limit: Some(2),
        ..Default::default()
    };
    let empty_page = db.find_page(&empty_filter).unwrap();
    assert!(empty_page.items.is_empty());
    assert!(!empty_page.has_more);
    assert!(empty_page.next_cursor.is_none());
}

#[test]
fn find_enrich_diagnose_and_metric_formatting_preserve_contract() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("hot");
    std::fs::create_dir_all(&root).unwrap();

    let mut storage_roots: HashMap<&str, &Path> = HashMap::new();
    storage_roots.insert("hot", root.as_path());
    let missing_root = dir.path().join("offline_drive");
    storage_roots.insert("off", missing_root.as_path());

    let mut row = FindRow {
        file_id: 1,
        asset_id: Some(10),
        asset_public_id: None,
        storage_id: "hot".into(),
        rel_path: "2025/IMG_0001.JPG".into(),
        full_path: None,
        byte_size: 2048,
        format: "JPEG".into(),
        role: "original".into(),
        presence: "present".into(),
        captured_at: Some("2025-05-01 12:00:00".into()),
        camera_model: Some("Canon EOS R7".into()),
        lens_model: Some("RF50mm".into()),
        focal_length_mm: Some(50.0),
        focal_length_35mm: None,
        f_number: Some(2.8),
        shutter_speed_str: Some("1/500".into()),
        iso: Some(400),
        duration_ms: None,
        fps: None,
    };

    enrich::enrich_find_rows(
        std::slice::from_mut(&mut row),
        &storage_roots,
        &HashMap::new(),
    );
    assert_eq!(
        row.full_path.as_deref(),
        Some(root.join("2025").join("IMG_0001.JPG").to_string_lossy().as_ref())
    );
    // R7 APS-C 1.6x -> 50 * 1.6 = 80.0mm eq
    assert_eq!(row.focal_length_35mm, Some(80.0));
    assert_eq!(render::format_row_metric(&row), "ISO400");

    // Video metric formatting
    let mut vid = row.clone();
    vid.format = "MP4".into();
    vid.duration_ms = Some(12_340);
    assert_eq!(render::format_row_metric(&vid), "12.3s");

    // Diagnostics: unconfigured storage -> Offline
    let mut uncfg = row.clone();
    uncfg.storage_id = "unknown".into();
    let d_uncfg = enrich::diagnose_find_row(&uncfg, None, &storage_roots);
    assert_eq!(d_uncfg.verdict, FileHealthVerdict::Offline);

    // Diagnostics: offline root -> Offline
    let mut off = row.clone();
    off.storage_id = "off".into();
    let d_off = enrich::diagnose_find_row(&off, None, &storage_roots);
    assert_eq!(d_off.verdict, FileHealthVerdict::Offline);

    // Diagnostics: traversal rel_path -> Unreadable
    let mut trav = row.clone();
    trav.rel_path = "../escape.jpg".into();
    let d_trav = enrich::diagnose_find_row(&trav, None, &storage_roots);
    assert_eq!(d_trav.verdict, FileHealthVerdict::Unreadable);
}

#[test]
fn find_copy_to_preflight_rejects_file_destination_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let file_dest = dir.path().join("not_a_dir.txt");
    std::fs::write(&file_dest, b"x").unwrap();

    // Direct file as destination -> refused
    assert!(copy_to::preflight_copy_dest_dir(&file_dest).is_err());
    // Child under a regular file -> refused
    assert!(copy_to::preflight_copy_dest_dir(&file_dest.join("sub")).is_err());
    // Non-existent path under valid directory -> allowed
    assert!(copy_to::preflight_copy_dest_dir(&dir.path().join("new_dir").join("sub")).is_ok());

    // Candidate selection prefers existing file on disk over missing copy
    let root_missing = dir.path().join("missing_root");
    let root_ok = dir.path().join("ok_root");
    std::fs::create_dir_all(&root_ok).unwrap();
    std::fs::write(root_ok.join("a.jpg"), b"abc").unwrap();

    let mut roots: HashMap<&str, &Path> = HashMap::new();
    roots.insert("s1", root_missing.as_path());
    roots.insert("s2", root_ok.as_path());

    let candidates = vec![
        CopyCandidateRow {
            file_id: 1,
            asset_id: Some(1),
            content_id: Some(100),
            storage_id: "s1".into(),
            storage_tier: "warm".into(),
            rel_path: "a.jpg".into(),
            role: "original".into(),
            format: "JPEG".into(),
            byte_size: 3,
            hash_algo: "blake3".into(),
            hash_hex: None,
        },
        CopyCandidateRow {
            file_id: 2,
            asset_id: Some(1),
            content_id: Some(100),
            storage_id: "s2".into(),
            storage_tier: "hot".into(),
            rel_path: "a.jpg".into(),
            role: "original".into(),
            format: "JPEG".into(),
            byte_size: 3,
            hash_algo: "blake3".into(),
            hash_hex: None,
        },
        CopyCandidateRow {
            file_id: 3,
            asset_id: Some(2),
            content_id: None,
            storage_id: "s2".into(),
            storage_tier: "hot".into(),
            rel_path: "b.xmp".into(),
            role: "sidecar".into(),
            format: "XMP".into(),
            byte_size: 10,
            hash_algo: "blake3".into(),
            hash_hex: None,
        },
    ];
    let chosen = copy_to::select_copy_candidates(&candidates, &roots);
    assert_eq!(chosen.len(), 2);
    assert_eq!(chosen[0].file_id, 2);
    assert_eq!(chosen[1].file_id, 3);
}
