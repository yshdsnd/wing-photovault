use std::path::{Path, PathBuf};

use crate::cli::*;
use crate::commands::{
    backup::{cmd_backup, cmd_sync_backup, SyncBackupOpts},
    conflict::{cmd_conflict, cmd_resolve_conflict, diagnose_conflict_pair},
    db::{cmd_db_backup, cmd_db_restore, cmd_normalize_lenses, DbBackupOpts, DbRestoreOpts},
    derivatives::cmd_derivatives_unlink,
    init::cmd_init,
    journal::{cmd_recover, parse_journal_target_specs, RecoverOpts},
    manifest::{cmd_emit_manifest, cmd_import_manifest},
    missing::cmd_prune_missing,
    move_cmd::{
        cmd_move, cmd_move_cascade, cmd_move_dispatch,
        execute::{evict_backed_archive_folder, verify_source_before_delete, SourcePreDeleteCheck},
        plan::{
            evaluate_cascade_authorization, plan_cascade_move, CascadeAuthDecision,
            CascadeSourceFilter,
        },
        MoveOpts,
    },
    quarantine::{cmd_quarantine, cmd_restore, QuarantineOpts},
    scan::{cmd_scan, ScanOpts},
    stats::{
        calc_backup_percent, format_stats_text, GearStatsRequest, PhotosStatsRequest,
        StatsCategory, StatsCommonOpts, StatsRequest, StorageStatsRequest,
    },
};
use crate::common::*;
use crate::trash::record_selector::parse_id_spec;
use crate::trash::{cmd_quarantine_to_trash, cmd_trash};
use crate::ux;
use clap::{CommandFactory, Parser};
use wing_photovault_core::config::{Config, StatsConfig, StorageConfig};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::model::{
    AccessMode, BackupMode, FileRole, HashAlgorithm, MediaType, ScanManifestRecord,
    StorageStatus, StorageTier,
};
use wing_photovault_core::platform::{META_BACKUP_DIR_NAME, QUARANTINE_DIR_NAME, TRASH_DIR_NAME};
use wing_photovault_db::{
    Database, DerivativeLinkOptions, FindFilter,
    FocalDistributionReport, JournalEntryInput, JournalFilter, JournalOpType, JournalState,
    UpsertFileInput,
};
use tempfile::tempdir;
use wing_photovault_core::model::{ExtractedMetadata, MediaKind};

#[test]
fn import_manifest_applies_lens_aliases_and_normalize_lenses_respects_dry_run() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let cfg_path = dir.path().join("wing-photovault.toml");
    let manifest_path = dir.path().join("nas.jsonl");

    let db_path_toml = db_path.to_string_lossy().replace('\\', "\\\\");
    let root_toml = dir.path().to_string_lossy().replace('\\', "\\\\");

    let write_cfg = |extra_aliases: &str| {
        let content = format!(
            r#"
[host]
id = "test-pc"
name = "Test PC"

[general]
db_path = "{db_path_toml}"

[exif.lens_aliases]
"Unknown 90mm" = "TAMRON SP AF90mm F/2.8 Di MACRO 1:1"
{extra_aliases}

[[storages]]
id = "nas_backup_eagle"
root = "{root_toml}"
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
"#
        );
        std::fs::write(&cfg_path, content).unwrap();
    };

    write_cfg("");

    // 1. Dry-run before DB exists must fail closed and NOT create a DB file
    assert!(cmd_normalize_lenses(&cfg_path, true, OutputFormat::Json).is_err());
    assert!(!db_path.exists());
    Database::create_new(&db_path).unwrap();

    // 2. Write manifest with two raw lens names (one aliased now, one aliased later)
    let rec1 = ScanManifestRecord {
        storage_id: "nas_backup_eagle".into(),
        rel_path: "2007/IMG_0001.CR2".into(),
        file_name: "IMG_0001.CR2".into(),
        file_stem: "IMG_0001".into(),
        ext: ".cr2".into(),
        byte_size: 1024,
        mtime_ns: 1000,
        ctime_ns: None,
        media_kind: MediaKind::Raw,
        format: "cr2".into(),
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: "0123456789abcdef0123456789abcdef".into(),
        partial_hash: None,
        metadata: Some(ExtractedMetadata {
            extractor: "exiftool-stay-open".into(),
            captured_at: Some("2007-05-01T10:00:00".into()),
            camera_model: Some("Canon EOS 20D".into()),
            lens_model_raw: Some("Unknown 90mm".into()),
            lens_model: Some("Unknown 90mm".into()),
            ..Default::default()
        }),
    };
    let rec2 = ScanManifestRecord {
        storage_id: "nas_backup_eagle".into(),
        rel_path: "2014/IMG_0002.CR2".into(),
        file_name: "IMG_0002.CR2".into(),
        file_stem: "IMG_0002".into(),
        ext: ".cr2".into(),
        byte_size: 2048,
        mtime_ns: 2000,
        ctime_ns: None,
        media_kind: MediaKind::Raw,
        format: "cr2".into(),
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: "fedcba9876543210fedcba9876543210".into(),
        partial_hash: None,
        metadata: Some(ExtractedMetadata {
            extractor: "native".into(),
            captured_at: Some("2014-06-01T10:00:00".into()),
            camera_model: Some("Canon EOS 6D".into()),
            lens_model_raw: Some("15-30mm".into()),
            lens_model: Some("15-30mm".into()),
            ..Default::default()
        }),
    };
    let manifest_body = format!(
        "{}\n{}\n",
        serde_json::to_string(&rec1).unwrap(),
        serde_json::to_string(&rec2).unwrap()
    );
    std::fs::write(&manifest_path, manifest_body).unwrap();

    cmd_import_manifest(&cfg_path, &manifest_path, None, true, OutputFormat::Json).unwrap();

    {
        let db = Database::open_read_only(&db_path).unwrap();
        let rows = db
            .find(&FindFilter {
                lens: Some("TAMRON SP AF90mm".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].lens_model.as_deref(),
            Some("TAMRON SP AF90mm F/2.8 Di MACRO 1:1")
        );
    }

    // 3. Add a new alias to config, run dry-run first (must not mutate DB), then real apply
    write_cfg(r#""15-30mm" = "SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL""#);

    cmd_normalize_lenses(&cfg_path, true, OutputFormat::Json).unwrap();
    {
        let db = Database::open_read_only(&db_path).unwrap();
        let rows = db
            .find(&FindFilter {
                lens: Some("SIGMA 15-30mm".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 0);
    }

    cmd_normalize_lenses(&cfg_path, false, OutputFormat::Json).unwrap();
    {
        let db = Database::open_read_only(&db_path).unwrap();
        let rows = db
            .find(&FindFilter {
                lens: Some("SIGMA 15-30mm".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].lens_model.as_deref(),
            Some("SIGMA 15-30mm F3.5-4.5 EX DG ASPHERICAL")
        );
    }
}

#[test]
fn stats_text_formatting_toggles_percentages_cleanly_and_handles_zero_totals() {
    use wing_photovault_db::BucketCount;
    use wing_photovault_db::StatsReport;

    let report = StatsReport {
        total_assets: 100,
        total_contents: 200,
        total_present_files: 200,
        total_present_bytes: 1_000_000,
        backed_up_contents: 150,
        backed_up_2plus_domains: 0,
        by_backup_domain: vec![],
        by_format: vec![
            BucketCount {
                label: "cr3".into(),
                count: 100,
                total_bytes: 800_000,
            },
            BucketCount {
                label: "jpeg".into(),
                count: 100,
                total_bytes: 200_000,
            },
        ],
        by_camera: vec![BucketCount {
            label: "Canon EOS R5m2".into(),
            count: 75,
            total_bytes: 0,
        }],
        by_lens: vec![BucketCount {
            label: "RF100-500mm F4.5-7.1 L IS USM".into(),
            count: 50,
            total_bytes: 0,
        }],
        by_storage: vec![],
    };

    let mut stats_cfg = StatsConfig::default();
    stats_cfg
        .camera_prices
        .insert("Canon EOS R5m2".into(), 600_000.0);
    stats_cfg
        .lens_prices
        .insert("RF100-500mm F4.5-7.1 L IS USM".into(), 360_000.0);

    let plain = format_stats_text(&report, None, None, None, &stats_cfg, &StatsRequest::default());
    assert!(plain.contains("Backed-up Contents: 150 / 200 (unbacked: 50)\n"));
    assert!(!plain.contains('%'));
    assert!(!plain.contains("JPY/shot"));

    let yearly = vec![wing_photovault_db::YearStatsRow {
        year: "2025".into(),
        assets: 75,
        active_days: 12,
        top_camera: Some("Canon EOS R5m2".into()),
        top_lens: Some("RF100-500mm F4.5-7.1 L IS USM".into()),
    }];
    let gh = wing_photovault_db::GearHistoryReport {
        cameras: vec![wing_photovault_db::GearTimelineRow {
            name: "Canon EOS R5m2".into(),
            assets: 75,
            active_days: 12,
            first_captured: Some("2025-01-05".into()),
            last_captured: Some("2025-11-20".into()),
            top_partner: Some("RF100-500mm F4.5-7.1 L IS USM".into()),
        }],
        lenses: vec![wing_photovault_db::GearTimelineRow {
            name: "RF100-500mm F4.5-7.1 L IS USM".into(),
            assets: 50,
            active_days: 10,
            first_captured: Some("2025-01-05".into()),
            last_captured: Some("2025-11-20".into()),
            top_partner: Some("Canon EOS R5m2".into()),
        }],
    };
    let fd = FocalDistributionReport {
        total_with_focal: 50,
        min_mm: Some(100.0),
        max_mm: Some(500.0),
        avg_mm: Some(420.0),
        buckets: vec![wing_photovault_db::FocalBucketRow {
            label: "401-500mm".into(),
            count: 40,
        }],
        top_exact_mm: vec![wing_photovault_db::FocalExactRow {
            focal_mm: 500,
            count: 35,
        }],
        equiv_35mm: Some(wing_photovault_db::Focal35DistributionReport {
            resolved_count: 50,
            converted_non_ff_count: 10,
            exif_35mm_count: 0,
            crop_calculated_count: 50,
            unresolved_count: 0,
            unresolved_cameras: vec![],
            applied_crop_factors: vec![wing_photovault_db::CameraCropSummary {
                camera: "Canon EOS R7".into(),
                crop_factor: 1.6,
                source: "builtin".into(),
                count: 10,
            }],
            min_mm: Some(100.0),
            max_mm: Some(800.0),
            avg_mm: Some(480.0),
            buckets: vec![wing_photovault_db::FocalBucketRow {
                label: "601-800mm".into(),
                count: 10,
            }],
            top_exact_mm: vec![wing_photovault_db::FocalExactRow {
                focal_mm: 800,
                count: 10,
            }],
        }),
    };

    // Default (Summary category) prints only the concise summary
    let concise = format_stats_text(&report, None, None, None, &stats_cfg, &StatsRequest::default());
    assert!(concise.contains("Logical Assets    : 100"));
    assert!(concise.contains("Unique Contents   : 200"));
    assert!(!concise.contains("By Format:"));
    assert!(!concise.contains("By Camera (Assets):"));
    assert!(!concise.contains("By Lens (Assets)"));
    assert!(!concise.contains("By Backup Domain"));

    let common_2025 = StatsCommonOpts {
        show_percent: true,
        year: Some("2025".into()),
        ..Default::default()
    };
    let storage_text = format_stats_text(
        &report,
        None,
        None,
        None,
        &stats_cfg,
        &StatsRequest {
            common: common_2025.clone(),
            category: StatsCategory::Storage(StorageStatsRequest {
                show_by_domain: true,
                show_by_format: true,
                ..Default::default()
            }),
        },
    );
    assert!(storage_text.contains("Filter            : year=2025"));
    assert!(storage_text.contains("Backed-up Contents: 150 / 200 (75.00%, unbacked: 50)"));
    assert!((calc_backup_percent(400_959, 400_960) - 99.99).abs() < 1e-9);
    assert!((calc_backup_percent(400_960, 400_960) - 100.0).abs() < 1e-9);
    assert!(storage_text.contains("50.00%"));
    assert!(storage_text.contains("80.00%"));

    let gear_text = format_stats_text(
        &report,
        None,
        Some(&gh),
        None,
        &stats_cfg,
        &StatsRequest {
            common: common_2025.clone(),
            category: StatsCategory::Gear(GearStatsRequest {
                show_gear_history: true,
                show_cost_per_shot: true,
                split_extenders: true,
                ..Default::default()
            }),
        },
    );
    assert!(gear_text.contains("75.00%)"));
    assert!(gear_text.contains("By Lens (Assets, split extenders):"));
    assert!(gear_text.contains("Camera Timeline (by first capture):"));
    assert!(gear_text.contains("2025-01-05 .. 2025-11-20"));
    assert!(gear_text.contains("Lens Timeline (by first capture, split extenders):"));
    assert!(gear_text.contains("[8000 JPY/shot]"));
    assert!(gear_text.contains("[7200 JPY/shot]"));
    assert!(gear_text.contains("Cost Per Shot Summary (JPY):"));

    let photos_text = format_stats_text(
        &report,
        Some(&yearly),
        None,
        Some(&fd),
        &stats_cfg,
        &StatsRequest {
            common: common_2025,
            category: StatsCategory::Photos(PhotosStatsRequest {
                show_by_year: true,
                show_focal_dist: true,
                show_focal_35mm: false,
            }),
        },
    );
    assert!(photos_text.contains("By Year (Assets):"));
    assert!(photos_text.contains("2025"));
    assert!(photos_text.contains("Focal Length Distribution"));
    assert!(photos_text.contains("500mm"));
    assert!(photos_text.contains("Focal Length Distribution (35mm Equivalent"));
    assert!(photos_text.contains("800mm eq"));
    assert!(photos_text.contains("Canon EOS R7"));

    // Zero-division guard on empty DB
    let empty = StatsReport {
        total_assets: 0,
        total_contents: 0,
        total_present_files: 0,
        total_present_bytes: 0,
        backed_up_contents: 0,
        backed_up_2plus_domains: 0,
        by_backup_domain: vec![],
        by_format: vec![],
        by_camera: vec![],
        by_lens: vec![],
        by_storage: vec![],
    };
    let empty_pct = format_stats_text(
        &empty,
        None,
        None,
        None,
        &stats_cfg,
        &StatsRequest {
            common: StatsCommonOpts {
                show_percent: true,
                ..Default::default()
            },
            category: StatsCategory::Gear(GearStatsRequest {
                show_cost_per_shot: true,
                ..Default::default()
            }),
        },
    );
    assert!(empty_pct.contains("Backed-up Contents: 0 / 0 (0.00%)"));
}

#[test]
fn check_report_and_default_import_target_work() {
    let dir = tempfile::tempdir().unwrap();
    let hot_root = dir.path().join("hot_j");
    let warm_root = dir.path().join("warm_d");
    let bak_root = dir.path().join("nas_eagle");
    std::fs::create_dir_all(&hot_root).unwrap();
    std::fs::create_dir_all(&warm_root).unwrap();
    std::fs::create_dir_all(&bak_root).unwrap();

    let db_path = dir.path().join("check_test.db");
    Database::create_new(&db_path).unwrap();
    let cfg = Config {
        host: wing_photovault_core::config::HostConfig {
            id: "ikaros".into(),
            name: "Ikaros".into(),
        },
        general: wing_photovault_core::config::GeneralConfig {
            db_path: db_path.clone(),
            ..Default::default()
        },
        scan: Default::default(),
        hash: Default::default(),
        performance: Default::default(),
        exif: Default::default(),
        stats: Default::default(),
        trash: Default::default(),
        jobs: Default::default(),
        schedule: Default::default(),
        storages: vec![
            StorageConfig {
                id: "ssd_warm_d".into(),
                root: warm_root.clone(),
                media: MediaType::Ssd,
                tier: StorageTier::Warm,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::None,
                failure_domain: Some("ikaros-sata-d".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: Some(65),
                io_workers: None,
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
            StorageConfig {
                id: "ssd_hot_j".into(),
                root: hot_root.clone(),
                media: MediaType::Nvme,
                tier: StorageTier::Hot,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::None,
                failure_domain: Some("ikaros-nvme-j".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: Some(110),
                io_workers: None,
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
            StorageConfig {
                id: "nas_backup_eagle".into(),
                root: bak_root.clone(),
                media: MediaType::Nas,
                tier: StorageTier::Backup,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::Managed,
                failure_domain: Some("nas-eagle".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: Some(20),
                io_workers: Some(4),
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
        ],
    };

    // Highest-priority online hot storage should be auto-selected for `wingpv import`
    let chosen = ux::select_default_import_target(&cfg).unwrap();
    assert_eq!(chosen.id, "ssd_hot_j");

    // Populate 1 unbacked file in DB and verify `build_check_report`
    let db = Database::open(&db_path).unwrap();
    db.upsert_host("ikaros", "Ikaros", "windows").unwrap();
    for s in &cfg.storages {
        db.upsert_storage(s, "ikaros", StorageStatus::Online).unwrap();
    }
    let run_id = db.start_scan_run("ssd_hot_j", "full").unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "ssd_hot_j".into(),
            rel_path: "2026/IMG_0001.JPG".into(),
            file_name: "IMG_0001.JPG".into(),
            file_stem: "IMG_0001".into(),
            ext: ".jpg".into(),
            byte_size: 8192,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: wing_photovault_core::model::MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "abc123".into(),
            partial_hash: None,
            metadata: None,
        }],
        run_id,
    )
    .unwrap();

    let report = ux::build_check_report_with_options(
        &cfg,
        &db,
        false,
        true,
        wing_photovault_core::config::UiLang::En,
    )
    .unwrap();
    assert_eq!(report.unbacked_contents, 1);
    assert_eq!(report.unbacked_bytes, 8192);
    assert_eq!(report.unbacked_by_storage.len(), 1);
    assert_eq!(report.unbacked_by_storage[0].storage_id, "ssd_hot_j");
    assert!(report
        .recommendations
        .iter()
        .any(|r| r.command == "wingpv backup"));
}

#[test]
fn all_subcommands_and_options_have_japanese_translations() {
    let cmd = ux::localize_cli_command(
        Cli::command(),
        wing_photovault_core::config::UiLang::Ja,
        true,
    );
    let has_non_ascii = |s: &str| !s.is_ascii();

    for arg in cmd.get_arguments() {
        let h = arg.get_help().map(|s| s.to_string()).unwrap_or_default();
        assert!(
            has_non_ascii(&h),
            "root option '{}' is missing Japanese help: {:?}",
            arg.get_id(),
            h
        );
    }

    for sub in cmd.get_subcommands() {
        let about = sub.get_about().map(|s| s.to_string()).unwrap_or_default();
        assert!(
            has_non_ascii(&about),
            "subcommand '{}' is missing Japanese about: {:?}",
            sub.get_name(),
            about
        );
        for arg in sub.get_arguments() {
            let h = arg.get_help().map(|s| s.to_string()).unwrap_or_default();
            assert!(
                has_non_ascii(&h),
                "subcommand '{}' option '{}' is missing Japanese help: {:?}",
                sub.get_name(),
                arg.get_id(),
                h
            );
        }
        for nested in sub.get_subcommands() {
            let n_about = nested.get_about().map(|s| s.to_string()).unwrap_or_default();
            assert!(
                has_non_ascii(&n_about),
                "nested subcommand '{} {}' is missing Japanese about: {:?}",
                sub.get_name(),
                nested.get_name(),
                n_about
            );
            for arg in nested.get_arguments() {
                let h = arg.get_help().map(|s| s.to_string()).unwrap_or_default();
                assert!(
                    has_non_ascii(&h),
                    "nested subcommand '{} {}' option '{}' is missing Japanese help: {:?}",
                    sub.get_name(),
                    nested.get_name(),
                    arg.get_id(),
                    h
                );
            }
        }
    }
}

#[test]
fn recover_holds_unverified_entries_and_preserves_unowned_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let ro_root = dir.path().join("ro_nas");
    std::fs::create_dir_all(&hot_root).unwrap();
    std::fs::create_dir_all(&ro_root).unwrap();

    let db_path = dir.path().join("test.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let cfg = Config {
        host: wing_photovault_core::config::HostConfig {
            id: "test-host".into(),
            name: "Test Host".into(),
        },
        general: wing_photovault_core::config::GeneralConfig {
            db_path: db_path.clone(),
            ..Default::default()
        },
        storages: vec![
            StorageConfig {
                id: "ssd_hot".into(),
                root: hot_root.clone(),
                media: wing_photovault_core::model::MediaType::Nvme,
                tier: StorageTier::Hot,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::None,
                failure_domain: Some("dom-hot".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: None,
                io_workers: None,
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
            StorageConfig {
                id: "nas_ro".into(),
                root: ro_root.clone(),
                media: wing_photovault_core::model::MediaType::Nas,
                tier: StorageTier::Backup,
                access_mode: AccessMode::ReadOnly,
                backup_mode: BackupMode::External,
                failure_domain: Some("dom-nas".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: None,
                io_workers: None,
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
        ],
        ..Default::default()
    };
    wing_photovault_core::config_edit::save_config_safely(&cfg_path, None, &cfg).unwrap();

    let db = Database::open(&db_path).unwrap();
    db.upsert_host("test-host", "Test Host", "windows").unwrap();
    for s in &cfg.storages {
        db.upsert_storage(s, "test-host", StorageStatus::Online)
            .unwrap();
    }
    let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "ssd_hot".into(),
            rel_path: "2026/IMG_0001.JPG".into(),
            file_name: "IMG_0001.JPG".into(),
            file_stem: "IMG_0001".into(),
            ext: ".jpg".into(),
            byte_size: 1024,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: wing_photovault_core::model::MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "hash001".into(),
            partial_hash: None,
            metadata: None,
        }],
        run_id,
    )
    .unwrap();

    // Insert 2 incomplete journal rows: one superseded (dst present), one interrupted
    db.insert_journal_entry(&JournalEntryInput {
        op_group_id: "g1".into(),
        op_type: JournalOpType::Import,
        state: JournalState::Planned,
        host_id: Some("test-host".into()),
        asset_id: None,
        file_id: None,
        src_storage_id: None,
        src_rel_path: Some("L:\\DCIM\\IMG_0001.JPG".into()),
        dst_storage_id: Some("ssd_hot".into()),
        dst_rel_path: Some("2026/IMG_0001.JPG".into()),
        expected_algo: Some("blake3".into()),
        expected_hash: Some("hash001".into()),
        actual_hash: None,
        byte_size: Some(1024),
        error_message: None,
    })
    .unwrap();
    db.insert_journal_entry(&JournalEntryInput {
        op_group_id: "g2".into(),
        op_type: JournalOpType::Backup,
        state: JournalState::Planned,
        host_id: Some("test-host".into()),
        asset_id: None,
        file_id: None,
        src_storage_id: Some("ssd_hot".into()),
        src_rel_path: Some("2026/IMG_0002.JPG".into()),
        dst_storage_id: Some("nas_ro".into()),
        dst_rel_path: Some("2026/IMG_0002.JPG".into()),
        expected_algo: None,
        expected_hash: None,
        actual_hash: None,
        byte_size: Some(2048),
        error_message: None,
    })
    .unwrap();
    drop(db);

    let hot_photo = hot_root.join("IMG_0001.JPG");
    let hot_tmp = hot_root.join(".wingpv-copy-999999-1.tmp");
    let ro_tmp = ro_root.join(".wingpv-copy-999999-2.tmp");
    std::fs::write(&hot_photo, b"real-photo").unwrap();
    std::fs::write(&hot_tmp, b"partial-tmp").unwrap();
    std::fs::write(&ro_tmp, b"ro-tmp").unwrap();

    // 1. Dry-run must leave DB and files completely untouched
    cmd_recover(
        &cfg_path,
        RecoverOpts {
            reconcile_incomplete: true,
            cleanup_tmp: true,
            storage_filter: None,
            min_age_mins: 0,
            limit: None,
            resolve_failed: false,
            ack_ids: &[],
            ignore_ids: &[],
            reason: None,
            dry_run: true,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap_err();
    let db = Database::open_read_only(&db_path).unwrap();
    assert_eq!(
        db.list_journal_entries(&JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: true,
            limit: None,
        })
        .unwrap()
        .len(),
        2
    );
    drop(db);
    assert!(hot_tmp.exists());
    assert!(ro_tmp.exists());

    // 2. Apply recovery: inconclusive evidence keeps both entries pending and preserves files
    cmd_recover(
        &cfg_path,
        RecoverOpts {
            reconcile_incomplete: true,
            cleanup_tmp: true,
            storage_filter: None,
            min_age_mins: 0,
            limit: None,
            resolve_failed: false,
            ack_ids: &[],
            ignore_ids: &[],
            reason: None,
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap_err();
    let db = Database::open_read_only(&db_path).unwrap();
    assert_eq!(db
        .list_journal_entries(&JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: true,
            limit: None,
        })
        .unwrap()
        .len(), 2);
    let rolled = db
        .list_journal_entries(&JournalFilter {
            op_type: None,
            state: Some("rolled_back".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert!(rolled.is_empty());
    assert!(hot_photo.exists());
    assert!(hot_tmp.exists());
    assert!(ro_tmp.exists()); // read_only / external backup MUST stay untouched
    drop(db);

    // 3. Failed journal resolution: --resolve-failed auto-resolves removed source, --ack closes conflict
    let db = Database::open(&db_path).unwrap();
    let failed_removed_src_id = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "g-fail".into(),
            op_type: JournalOpType::Backup,
            state: JournalState::Failed,
            host_id: Some("test-host".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("ssd_hot".into()),
            src_rel_path: Some("2026/GONE.JPG".into()),
            dst_storage_id: Some("nas_ro".into()),
            dst_rel_path: Some("2026/GONE.JPG".into()),
            expected_algo: Some("blake3".into()),
            expected_hash: Some("deadbeef".into()),
            actual_hash: None,
            byte_size: Some(512),
            error_message: Some("destination offline".into()),
        })
        .unwrap();
    let failed_conflict_id = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "g-fail".into(),
            op_type: JournalOpType::Import,
            state: JournalState::Failed,
            host_id: Some("test-host".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: None,
            src_rel_path: Some("L:\\DCIM\\IMG_0009.JPG".into()),
            dst_storage_id: Some("ssd_hot".into()),
            dst_rel_path: Some("2026/IMG_0009.JPG".into()),
            expected_algo: Some("blake3".into()),
            expected_hash: Some("cafebabe".into()),
            actual_hash: None,
            byte_size: Some(1024),
            error_message: Some(
                "destination exists with different size/content (refusing overwrite)".into(),
            ),
        })
        .unwrap();
    drop(db);

    // Auto-resolve removed source only (conflict stays failed)
    cmd_recover(
        &cfg_path,
        RecoverOpts {
            reconcile_incomplete: false,
            cleanup_tmp: false,
            storage_filter: None,
            min_age_mins: 30,
            limit: None,
            resolve_failed: true,
            ack_ids: &[],
            ignore_ids: &[],
            reason: None,
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    let db = Database::open_read_only(&db_path).unwrap();
    assert_eq!(
        db.get_journal_entry(failed_removed_src_id)
            .unwrap()
            .unwrap()
            .state,
        "resolved"
    );
    assert_eq!(
        db.get_journal_entry(failed_conflict_id)
            .unwrap()
            .unwrap()
            .state,
        "failed"
    );
    drop(db);

    // Manual --ignore with group:<op_group_id> closes the remaining conflict as 'ignored' with audit reason
    cmd_recover(
        &cfg_path,
        RecoverOpts {
            reconcile_incomplete: false,
            cleanup_tmp: false,
            storage_filter: None,
            min_age_mins: 30,
            limit: None,
            resolve_failed: false,
            ack_ids: &[],
            ignore_ids: &["group:g-fail".to_string()],
            reason: Some("intentional test conflict"),
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    let db = Database::open_read_only(&db_path).unwrap();
    let ignored_row = db.get_journal_entry(failed_conflict_id).unwrap().unwrap();
    assert_eq!(ignored_row.state, "ignored");
    assert!(ignored_row
        .error_message
        .as_deref()
        .unwrap_or("")
        .contains("intentional test conflict"));
    // Verify range & comma target parsing
    let parsed = parse_journal_target_specs(
        &db,
        &["#1,3-5".to_string(), "4".to_string()],
    )
    .unwrap();
    assert_eq!(parsed, vec![(1, true), (3, false), (4, false), (5, false)]);
    assert_eq!(db
        .list_journal_entries(&JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: true,
            limit: None,
        })
        .unwrap()
        .len(), 2);
}

#[test]
fn db_backup_mirror_and_restore_work_with_read_only_protection() {
    let dir = tempfile::tempdir().unwrap();
    let managed_root = dir.path().join("managed_nas");
    let ro_root = dir.path().join("external_ro");
    std::fs::create_dir_all(&managed_root).unwrap();
    std::fs::create_dir_all(&ro_root).unwrap();

    let db_path = dir.path().join("prod.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let cfg = Config {
        host: wing_photovault_core::config::HostConfig {
            id: "ikaros".into(),
            name: "Ikaros".into(),
        },
        general: wing_photovault_core::config::GeneralConfig {
            db_path: db_path.clone(),
            ..Default::default()
        },
        storages: vec![
            StorageConfig {
                id: "nas_managed".into(),
                root: managed_root.clone(),
                media: MediaType::Nas,
                tier: StorageTier::Backup,
                access_mode: AccessMode::Managed,
                backup_mode: BackupMode::Managed,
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
            },
            StorageConfig {
                id: "nas_external".into(),
                root: ro_root.clone(),
                media: MediaType::Nas,
                tier: StorageTier::Backup,
                access_mode: AccessMode::ReadOnly,
                backup_mode: BackupMode::External,
                failure_domain: Some("nas-saturn".into()),
                backup_domain: None,
                sealed: false,
                min_free_gb: None,
                volume_id: None,
                priority: None,
                io_workers: None,
                io_group: None,
                exclude_paths: vec![],
                remote_scan: None,
            },
        ],
        ..Default::default()
    };
    wing_photovault_core::config_edit::save_config_safely(&cfg_path, None, &cfg).unwrap();

    let db = Database::open(&db_path).unwrap();
    db.upsert_host("ikaros", "Ikaros", "windows").unwrap();
    for s in &cfg.storages {
        db.upsert_storage(s, "ikaros", StorageStatus::Online)
            .unwrap();
    }
    let run_id = db.start_scan_run("nas_managed", "full").unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "nas_managed".into(),
            rel_path: "2026/IMG_9999.CR3".into(),
            file_name: "IMG_9999.CR3".into(),
            file_stem: "IMG_9999".into(),
            ext: ".cr3".into(),
            byte_size: 4096,
            mtime_ns: 100,
            ctime_ns: None,
            media_kind: wing_photovault_core::model::MediaKind::Raw,
            format: "cr3".into(),
            role: FileRole::Backup,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "snap_hash_9999".into(),
            partial_hash: None,
            metadata: None,
        }],
        run_id,
    )
    .unwrap();
    drop(db);

    // 1. Explicit read_only/external mirror target MUST fail closed
    let err = cmd_db_backup(
        &cfg_path,
        DbBackupOpts {
            output: None,
            keep: 5,
            mirror: true,
            mirror_storage: Some("nas_external"),
            dry_run: false,
        },
        OutputFormat::Json,
    );
    assert!(err.is_err());
    assert!(!ro_root.join(META_BACKUP_DIR_NAME).exists());

    // 2. Dry-run must not write anything
    let snap_out = dir.path().join("snap.db");
    cmd_db_backup(
        &cfg_path,
        DbBackupOpts {
            output: Some(&snap_out),
            keep: 5,
            mirror: true,
            mirror_storage: None,
            dry_run: true,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(!snap_out.exists());
    assert!(!managed_root.join(META_BACKUP_DIR_NAME).exists());

    // 3. Real db-backup with separate-domain mirror succeeds
    cmd_db_backup(
        &cfg_path,
        DbBackupOpts {
            output: Some(&snap_out),
            keep: 5,
            mirror: true,
            mirror_storage: None,
            dry_run: false,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(snap_out.is_file());
    let meta_dir = managed_root.join(META_BACKUP_DIR_NAME);
    assert!(meta_dir.join("wing-photovault.toml").is_file());

    // 4. Corrupt snapshot MUST fail closed on db-restore
    let bad_snap = dir.path().join("corrupt.db");
    std::fs::write(&bad_snap, b"not-a-sqlite-database").unwrap();
    assert!(cmd_db_restore(
        &cfg_path,
        DbRestoreOpts {
            backup_db: &bad_snap,
            to_db: Some(&dir.path().join("restored_bad.db")),
            config_from: None,
            dry_run: false,
        },
        OutputFormat::Json,
    )
    .is_err());

    // 5. Valid db-restore recovers full catalog cleanly
    let restored_path = dir.path().join("restored.db");
    cmd_db_restore(
        &cfg_path,
        DbRestoreOpts {
            backup_db: &snap_out,
            to_db: Some(&restored_path),
            config_from: None,
            dry_run: false,
        },
        OutputFormat::Json,
    )
    .unwrap();
    let restored_db = Database::open_read_only(&restored_path).unwrap();
    assert_eq!(restored_db.status().unwrap().total_assets, 1);
}

#[test]
fn delete_protects_backups_enforces_last_copy_guard_and_cleans_orphans() {
    let dir = tempfile::tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let bak_root = dir.path().join("bak");
    std::fs::create_dir_all(&hot_root).unwrap();
    std::fs::create_dir_all(&bak_root).unwrap();
    let db_path = dir.path().join("test.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");

    let toml = format!(
        r#"[host]
id = "test-host"
name = "Test Host"

[general]
db_path = "{}"

[[storages]]
id = "ssd_hot"
root = "{}"
media = "nvme"
tier = "hot"
access_mode = "managed"

[[storages]]
id = "nas_bak"
root = "{}"
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
"#,
        db_path.to_string_lossy().replace('\\', "/"),
        hot_root.to_string_lossy().replace('\\', "/"),
        bak_root.to_string_lossy().replace('\\', "/"),
    );
    std::fs::write(&cfg_path, toml).unwrap();

    let p_only = hot_root.join("bad_shot.jpg");
    let p_hot_dup = hot_root.join("backed.jpg");
    let p_bak_dup = bak_root.join("backed.jpg");
    std::fs::write(&p_only, b"only-copy-bytes").unwrap();
    std::fs::write(&p_hot_dup, b"backed-up-bytes").unwrap();
    std::fs::write(&p_bak_dup, b"backed-up-bytes").unwrap();

    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host("test-host", "Test Host", "windows").unwrap();
    for st in &cfg.storages {
        db.upsert_storage(st, "test-host", StorageStatus::Online).unwrap();
    }
    let r1 = db.start_scan_run("ssd_hot", "full").unwrap();
    let r2 = db.start_scan_run("nas_bak", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "bad_shot.jpg".into(),
                file_name: "bad_shot.jpg".into(),
                file_stem: "bad_shot".into(),
                ext: "jpg".into(),
                byte_size: 15,
                mtime_ns: 1,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h_only".into(),
                partial_hash: None,
                metadata: None,
            },
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "backed.jpg".into(),
                file_name: "backed.jpg".into(),
                file_stem: "backed".into(),
                ext: "jpg".into(),
                byte_size: 15,
                mtime_ns: 2,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: "h_backed".into(),
                partial_hash: None,
                metadata: None,
            },
        ],
        r1,
    )
    .unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "nas_bak".into(),
            rel_path: "backed.jpg".into(),
            file_name: "backed.jpg".into(),
            file_stem: "backed".into(),
            ext: "jpg".into(),
            byte_size: 15,
            mtime_ns: 2,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Backup,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: "h_backed".into(),
            partial_hash: None,
            metadata: None,
        }],
        r2,
    )
    .unwrap();
    drop(db);

    // 1. Refuses explicit trash --put on backup storage (Fail Closed)
    let mk_put = |target: &str, allow_last_copy: bool, yes: bool, dry_run: bool| TrashArgs {
        target: Some(target.into()),
        list: false,
        put: true,
        restore: None,
        restore_all: false,
        quarantine: None,
        quarantine_all: false,
        to: None,
        rename_on_conflict: false,
        delete: None,
        clean: false,
        expired: false,
        file_ids: vec![],
        asset_ids: vec![],
        allow_last_copy,
        limit: 50,
        yes,
        dry_run,
    };
    assert!(cmd_trash(
        &cfg_path,
        &mk_put("nas_bak:backed.jpg", true, true, false),
        true,
        OutputFormat::Json,
    )
    .is_err());
    assert!(p_bak_dup.exists());

    // 2. Dry-run leaves last-copy file untouched
    cmd_trash(
        &cfg_path,
        &mk_put("ssd_hot:bad_shot.jpg", false, true, true),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(p_only.exists());

    // 3. Refuses last-copy trash --put without --allow-last-copy even with --yes
    assert!(cmd_trash(
        &cfg_path,
        &mk_put("ssd_hot:bad_shot.jpg", false, true, false),
        true,
        OutputFormat::Json,
    )
    .is_err());
    assert!(p_only.exists());

    // 4. Succeeds on last copy with --allow-last-copy --yes (O(1) rename into .wing-photovault-trash/)
    cmd_trash(
        &cfg_path,
        &mk_put("ssd_hot:bad_shot.jpg", true, true, false),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(!p_only.exists());

    // 4b. Restore brings it back with preserved Asset ID, then re-trash it
    let restore_args = TrashArgs {
        target: None,
        list: false,
        put: false,
        restore: Some("1".into()),
        restore_all: false,
        quarantine: None,
        quarantine_all: false,
        to: None,
        rename_on_conflict: false,
        delete: None,
        clean: false,
        expired: false,
        file_ids: vec![],
        asset_ids: vec![],
        allow_last_copy: false,
        limit: 50,
        yes: true,
        dry_run: false,
    };
    cmd_trash(&cfg_path, &restore_args, true, OutputFormat::Json).unwrap();
    assert!(p_only.exists());

    cmd_trash(
        &cfg_path,
        &mk_put("ssd_hot:bad_shot.jpg", true, true, false),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(!p_only.exists());

    // 5. Non-last copy trashes with --yes without needing --allow-last-copy, keeping backup copy intact
    cmd_trash(
        &cfg_path,
        &mk_put("ssd_hot:backed.jpg", false, true, false),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(!p_hot_dup.exists());
    assert!(p_bak_dup.exists());

    // 6. Clean permanently deletes both trashed items (including LAST COPY without zombie-blocking) & cleans orphans
    let clean_args = TrashArgs {
        target: None,
        list: false,
        put: false,
        restore: None,
        restore_all: false,
        quarantine: None,
        quarantine_all: false,
        to: None,
        rename_on_conflict: false,
        delete: None,
        clean: true,
        expired: false,
        file_ids: vec![],
        asset_ids: vec![],
        allow_last_copy: false,
        limit: 50,
        yes: true,
        dry_run: false,
    };
    cmd_trash(&cfg_path, &clean_args, true, OutputFormat::Json).unwrap();
    assert!(p_bak_dup.exists());

    let db = Database::open_read_only(&db_path).unwrap();
    let st = db.status().unwrap();
    assert_eq!(st.total_present_files, 1);
    // The catalog preserves logical ownership after the last physical copy is discarded.
    assert_eq!(st.total_assets, 2);
    assert_eq!(st.total_contents, 2);
    let j_put = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("trash_put".into()),
            state: Some("committed".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert_eq!(j_put.len(), 3);
    let j_del = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("trash_delete".into()),
            state: Some("committed".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert_eq!(j_del.len(), 2);

    // Verify parse_id_spec supports single, range, and comma-separated lists and rejects invalid specs
    assert_eq!(parse_id_spec("12").unwrap(), vec![12]);
    assert_eq!(parse_id_spec("1-3,7,2-4").unwrap(), vec![1, 2, 3, 4, 7]);
    assert!(parse_id_spec("5-2").is_err());
    assert!(parse_id_spec("0").is_err());
    assert!(parse_id_spec("").is_err());
}

#[test]
fn move_preserves_asset_id_protects_unbacked_and_pinned_and_supports_free_gb() {
    let dir = tempfile::tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let warm_root = dir.path().join("warm");
    let bak_root = dir.path().join("bak");
    std::fs::create_dir_all(hot_root.join("2024/2024_01_01")).unwrap();
    std::fs::create_dir_all(hot_root.join("2025/2025_06_01")).unwrap();
    std::fs::create_dir_all(&warm_root).unwrap();
    std::fs::create_dir_all(&bak_root).unwrap();
    let db_path = dir.path().join("test.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");

    let toml = format!(
        r#"[host]
id = "test-host"
name = "Test Host"

[general]
db_path = "{}"

[[storages]]
id = "ssd_hot"
root = "{}"
media = "nvme"
tier = "hot"
access_mode = "managed"

[[storages]]
id = "ssd_warm"
root = "{}"
media = "ssd"
tier = "warm"
access_mode = "managed"

[[storages]]
id = "nas_bak"
root = "{}"
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
"#,
        db_path.to_string_lossy().replace('\\', "/"),
        hot_root.to_string_lossy().replace('\\', "/"),
        warm_root.to_string_lossy().replace('\\', "/"),
        bak_root.to_string_lossy().replace('\\', "/"),
    );
    std::fs::write(&cfg_path, toml).unwrap();

    let p_old_backed = hot_root.join("2024/2024_01_01/old.jpg");
    let p_old_pinned = hot_root.join("2024/2024_01_01/pinned.jpg");
    let p_new_unbacked = hot_root.join("2025/2025_06_01/unbacked.jpg");
    std::fs::write(&p_old_backed, b"old-backed-photo").unwrap();
    std::fs::write(&p_old_pinned, b"old-pinned-photo").unwrap();
    std::fs::write(&p_new_unbacked, b"new-unbacked-pic").unwrap();

    let h_old = wing_photovault_core::hashing::hash_file(
        &p_old_backed,
        HashAlgorithm::Blake3,
        false,
    )
    .unwrap()
    .hash_hex;
    let h_pin = wing_photovault_core::hashing::hash_file(
        &p_old_pinned,
        HashAlgorithm::Blake3,
        false,
    )
    .unwrap()
    .hash_hex;
    let h_unb = wing_photovault_core::hashing::hash_file(
        &p_new_unbacked,
        HashAlgorithm::Blake3,
        false,
    )
    .unwrap()
    .hash_hex;

    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host("test-host", "Test Host", "windows").unwrap();
    for st in &cfg.storages {
        db.upsert_storage(st, "test-host", StorageStatus::Online).unwrap();
    }
    let r_hot = db.start_scan_run("ssd_hot", "full").unwrap();
    let r_bak = db.start_scan_run("nas_bak", "full").unwrap();
    let mk_meta = |ts: &str| {
        Some(wing_photovault_core::model::ExtractedMetadata {
            extractor: "native".into(),
            captured_at: Some(ts.into()),
            ..Default::default()
        })
    };
    db.upsert_scanned_batch(
        &[
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "2024/2024_01_01/old.jpg".into(),
                file_name: "old.jpg".into(),
                file_stem: "old".into(),
                ext: "jpg".into(),
                byte_size: 16,
                mtime_ns: 1,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_old.clone(),
                partial_hash: None,
                metadata: mk_meta("2024-01-01T10:00:00"),
            },
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "2024/2024_01_01/pinned.jpg".into(),
                file_name: "pinned.jpg".into(),
                file_stem: "pinned".into(),
                ext: "jpg".into(),
                byte_size: 16,
                mtime_ns: 2,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_pin.clone(),
                partial_hash: None,
                metadata: mk_meta("2024-01-01T10:01:00"),
            },
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "2025/2025_06_01/unbacked.jpg".into(),
                file_name: "unbacked.jpg".into(),
                file_stem: "unbacked".into(),
                ext: "jpg".into(),
                byte_size: 16,
                mtime_ns: 3,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_unb,
                partial_hash: None,
                metadata: mk_meta("2025-06-01T10:00:00"),
            },
        ],
        r_hot,
    )
    .unwrap();
    // Back up old.jpg and pinned.jpg on nas_bak (unbacked.jpg has NO backup)
    db.upsert_scanned_batch(
        &[
            UpsertFileInput {
                storage_id: "nas_bak".into(),
                rel_path: "2024/2024_01_01/old.jpg".into(),
                file_name: "old.jpg".into(),
                file_stem: "old".into(),
                ext: "jpg".into(),
                byte_size: 16,
                mtime_ns: 1,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_old,
                partial_hash: None,
                metadata: mk_meta("2024-01-01T10:00:00"),
            },
            UpsertFileInput {
                storage_id: "nas_bak".into(),
                rel_path: "2024/2024_01_01/pinned.jpg".into(),
                file_name: "pinned.jpg".into(),
                file_stem: "pinned".into(),
                ext: "jpg".into(),
                byte_size: 16,
                mtime_ns: 2,
                ctime_ns: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Backup,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_pin,
                partial_hash: None,
                metadata: mk_meta("2024-01-01T10:01:00"),
            },
        ],
        r_bak,
    )
    .unwrap();

    // Record original Asset ID of old.jpg and pin pinned.jpg
    let old_rows = db
        .find(&FindFilter {
            storage_id: Some("ssd_hot".into()),
            path_contains: Some("old.jpg".into()),
            ..Default::default()
        })
        .unwrap();
    let orig_old_asset_id = old_rows[0].asset_id.unwrap();
    let pin_rows = db
        .find(&FindFilter {
            storage_id: Some("ssd_hot".into()),
            path_contains: Some("pinned.jpg".into()),
            ..Default::default()
        })
        .unwrap();
    db.set_asset_hot_pinned(&[pin_rows[0].asset_id.unwrap()], true)
        .unwrap();
    drop(db);

    // 1. Refuse moving to/from backup tier
    assert!(cmd_move(
        &cfg_path,
        MoveOpts {
            from_storage_id: "ssd_hot",
            to_storage_id: Some("nas_bak"),
            list_folders: false,
            path_prefix: Some("2024/2024_01_01"),
            year: None,
            from_date: None,
            to_date: None,
            older_than_days: None,
            free_gb: None,
            allow_unbacked: false,
            include_pinned: false,
            workers_override: Some(2),
            yes: true,
            dry_run: false,
            quiet: true,
        },
        OutputFormat::Json,
    )
    .is_err());

    // 2. Move with --free-gb 0.000001 (oldest-first): moves ONLY old.jpg; protects pinned.jpg and unbacked.jpg!
    cmd_move(
        &cfg_path,
        MoveOpts {
            from_storage_id: "ssd_hot",
            to_storage_id: Some("ssd_warm"),
            list_folders: false,
            path_prefix: None,
            year: None,
            from_date: None,
            to_date: None,
            older_than_days: None,
            free_gb: Some(0.000_001),
            allow_unbacked: false,
            include_pinned: false,
            workers_override: Some(2),
            yes: true,
            dry_run: false,
            quiet: true,
        },
        OutputFormat::Json,
    )
    .unwrap();

    assert!(!p_old_backed.exists());
    assert!(warm_root.join("2024/2024_01_01/old.jpg").exists());
    assert!(p_old_pinned.exists()); // hot_pinned protected!
    assert!(p_new_unbacked.exists()); // unbacked protected!

    // Verify Asset ID was strictly preserved on ssd_warm and journal committed
    let db = Database::open_read_only(&db_path).unwrap();
    let moved_rows = db
        .find(&FindFilter {
            storage_id: Some("ssd_warm".into()),
            path_contains: Some("old.jpg".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(moved_rows.len(), 1);
    assert_eq!(moved_rows[0].asset_id, Some(orig_old_asset_id));
    let j = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("move".into()),
            state: Some("committed".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert_eq!(j.len(), 1);
}

#[test]
fn resolve_conflict_use_backup_and_rename_src_preserve_invariants() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("vault.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    let hot_root = tmp.path().join("hot");
    let bak_root = tmp.path().join("bak");
    let q_root = tmp.path().join("quarantine");
    std::fs::create_dir_all(hot_root.join("2017/2017_12_24")).unwrap();
    std::fs::create_dir_all(bak_root.join("2017/2017_12_24")).unwrap();

    let p_hot_cr2 = hot_root.join("2017/2017_12_24/IMG_1044.CR2");
    let p_bak_cr2 = bak_root.join("2017/2017_12_24/IMG_1044.CR2");
    let p_hot_jpg = hot_root.join("2017/2017_12_24/IMG_1047.JPG");
    let p_bak_jpg = bak_root.join("2017/2017_12_24/IMG_1047.JPG");

    std::fs::write(&p_hot_cr2, b"picasa-small-cr2").unwrap();
    std::fs::write(&p_bak_cr2, b"full-original-29mb-cr2-content").unwrap();
    std::fs::write(&p_hot_jpg, b"picasa-small-jpg").unwrap();
    std::fs::write(&p_bak_jpg, b"full-original-9mb-jpg-content").unwrap();

    let cfg_text = format!(
        r#"[general]
db_path = "{}"

[host]
id = "h1"
name = "TestHost"

[[storages]]
id = "hdd_archive"
root = "{}"
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "local"

[[storages]]
id = "nas_bak"
root = "{}"
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
failure_domain = "nas"

[[storages]]
id = "q_local"
root = "{}"
media = "ssd"
tier = "quarantine"
access_mode = "managed"
backup_mode = "none"
failure_domain = "local"
"#,
        db_path.display().to_string().replace('\\', "\\\\"),
        hot_root.display().to_string().replace('\\', "\\\\"),
        bak_root.display().to_string().replace('\\', "\\\\"),
        q_root.display().to_string().replace('\\', "\\\\"),
    );
    std::fs::write(&cfg_path, cfg_text).unwrap();
    std::fs::create_dir_all(&q_root).unwrap();

    cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();
    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    // Insert a failed conflict journal entry for IMG_1044.CR2 and IMG_1047.JPG
    let db = Database::open(&db_path).unwrap();
    let bak_cr2_detail = db
        .get_file_conflict_detail("nas_bak", "2017/2017_12_24/IMG_1044.CR2")
        .unwrap()
        .unwrap();
    let hot_jpg_detail = db
        .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1047.JPG")
        .unwrap()
        .unwrap();
    let jid_cr2 = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "g-conf".into(),
            op_type: JournalOpType::Backup,
            state: JournalState::Failed,
            host_id: Some("h1".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("hdd_archive".into()),
            src_rel_path: Some("2017/2017_12_24/IMG_1044.CR2".into()),
            dst_storage_id: Some("nas_bak".into()),
            dst_rel_path: Some("2017/2017_12_24/IMG_1044.CR2".into()),
            expected_algo: Some("blake3".into()),
            expected_hash: None,
            actual_hash: None,
            byte_size: Some(16),
            error_message: Some("destination exists with different size/content".into()),
        })
        .unwrap();
    let jid_jpg = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "g-conf".into(),
            op_type: JournalOpType::Backup,
            state: JournalState::Failed,
            host_id: Some("h1".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("hdd_archive".into()),
            src_rel_path: Some("2017/2017_12_24/IMG_1047.JPG".into()),
            dst_storage_id: Some("nas_bak".into()),
            dst_rel_path: Some("2017/2017_12_24/IMG_1047.JPG".into()),
            expected_algo: Some("blake3".into()),
            expected_hash: None,
            actual_hash: None,
            byte_size: Some(16),
            error_message: Some("destination exists with different size/content".into()),
        })
        .unwrap();
    drop(db);

    // 1. Fail Closed: refusing to mutate read_only backup storage as --storage
    let ro_err = cmd_resolve_conflict(
        &cfg_path,
        &ResolveConflictArgs {
            journal_id: None,
            storage: Some("nas_bak".into()),
            path: Some("2017/2017_12_24/IMG_1044.CR2".into()),
            path_prefix: None,
            all: false,
            from: Some("hdd_archive".into()),
            mode: ResolveConflictMode::UseBackup,
            suffix: "_conflict".into(),
            quarantine_to: None,
            allow_larger_src: false,
            limit: 30,
            dry_run: false,
            yes: true,
        },
        true,
        OutputFormat::Json,
    );
    assert!(ro_err.is_err());

    // 2. Dry-run use-backup must NOT mutate disk or DB
    cmd_resolve_conflict(
        &cfg_path,
        &ResolveConflictArgs {
            journal_id: Some(jid_cr2),
            storage: None,
            path: None,
            path_prefix: None,
            all: false,
            from: None,
            mode: ResolveConflictMode::UseBackup,
            suffix: "_conflict".into(),
            quarantine_to: None,
            allow_larger_src: false,
            limit: 30,
            dry_run: true,
            yes: true,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(std::fs::read(&p_hot_cr2).unwrap(), b"picasa-small-cr2");

    // 3. Apply use-backup: old src is quarantined, src is replaced with backup original, journal resolved
    cmd_resolve_conflict(
        &cfg_path,
        &ResolveConflictArgs {
            journal_id: Some(jid_cr2),
            storage: None,
            path: None,
            path_prefix: None,
            all: false,
            from: None,
            mode: ResolveConflictMode::UseBackup,
            suffix: "_conflict".into(),
            quarantine_to: None,
            allow_larger_src: false,
            limit: 30,
            dry_run: false,
            yes: true,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(&p_hot_cr2).unwrap(),
        b"full-original-29mb-cr2-content"
    );
    assert_eq!(
        std::fs::read(&p_bak_cr2).unwrap(),
        b"full-original-29mb-cr2-content"
    );
    let db = Database::open_read_only(&db_path).unwrap();
    let replaced = db
        .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1044.CR2")
        .unwrap()
        .unwrap();
    assert_eq!(replaced.content_id, bak_cr2_detail.content_id);
    assert_eq!(replaced.asset_id, bak_cr2_detail.asset_id);
    assert_eq!(
        db.get_journal_entry(jid_cr2).unwrap().unwrap().state,
        "resolved"
    );
    let qrecs = db.list_quarantine_records(true, None).unwrap();
    assert_eq!(qrecs.len(), 1);
    assert_eq!(
        std::fs::read(&qrecs[0].quarantine_path).unwrap(),
        b"picasa-small-cr2"
    );
    let qid_str = qrecs[0].id.to_string();
    drop(db);

    // 3b. Regression guard: moving the replaced quarantined file to trash and cleaning trash
    //     must succeed without `--allow-last-copy` AND MUST NOT delete or corrupt the healthy
    //     restored `files` row at `hdd_archive:/2017/2017_12_24/IMG_1044.CR2`!
    cmd_quarantine_to_trash(
        &cfg_path,
        Some(&qid_str),
        false,
        false,
        false,
        true,
        true,
        OutputFormat::Json,
    )
    .unwrap();
    cmd_trash(
        &cfg_path,
        &TrashArgs {
            target: None,
            list: false,
            put: false,
            restore: None,
            restore_all: false,
            quarantine: None,
            quarantine_all: false,
            to: None,
            rename_on_conflict: false,
            delete: None,
            clean: true,
            expired: false,
            file_ids: vec![],
            asset_ids: vec![],
            allow_last_copy: false,
            limit: 100,
            yes: true,
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(&p_hot_cr2).unwrap(),
        b"full-original-29mb-cr2-content"
    );
    let db = Database::open_read_only(&db_path).unwrap();
    let still_present = db
        .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1044.CR2")
        .unwrap()
        .expect("restored healthy files row must remain in DB after trash --clean");
    assert_eq!(still_present.presence, "present");
    assert_eq!(still_present.role, "original");
    assert_eq!(still_present.content_id, bak_cr2_detail.content_id);
    drop(db);

    // 4. Apply rename-src: IMG_1047.JPG -> IMG_1047_picasa.JPG on disk + DB (preserving file_id & asset_id)
    cmd_resolve_conflict(
        &cfg_path,
        &ResolveConflictArgs {
            journal_id: Some(jid_jpg),
            storage: None,
            path: None,
            path_prefix: None,
            all: false,
            from: None,
            mode: ResolveConflictMode::Rename,
            suffix: "_picasa".into(),
            quarantine_to: None,
            allow_larger_src: false,
            limit: 30,
            dry_run: false,
            yes: true,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(!p_hot_jpg.exists());
    let p_hot_jpg_renamed = hot_root.join("2017/2017_12_24/IMG_1047_picasa.JPG");
    assert_eq!(std::fs::read(&p_hot_jpg_renamed).unwrap(), b"picasa-small-jpg");
    let db = Database::open_read_only(&db_path).unwrap();
    let renamed = db
        .get_file_conflict_detail("hdd_archive", "2017/2017_12_24/IMG_1047_picasa.JPG")
        .unwrap()
        .unwrap();
    assert_eq!(renamed.file_id, hot_jpg_detail.file_id);
    assert_eq!(renamed.asset_id, hot_jpg_detail.asset_id);
    assert_eq!(
        db.get_journal_entry(jid_jpg).unwrap().unwrap().state,
        "resolved"
    );
    drop(db);

    // 5. Batch mode with `--path "2018/*"`: replaces src < dst, skips src >= dst (Fail Closed)
    std::fs::create_dir_all(hot_root.join("2018/2018_01_01")).unwrap();
    std::fs::create_dir_all(bak_root.join("2018/2018_01_01")).unwrap();
    let p_hot_small = hot_root.join("2018/2018_01_01/A.JPG");
    let p_bak_big = bak_root.join("2018/2018_01_01/A.JPG");
    let p_hot_bigger = hot_root.join("2018/2018_01_01/B.JPG");
    let p_bak_smaller = bak_root.join("2018/2018_01_01/B.JPG");
    std::fs::write(&p_hot_small, b"small").unwrap();
    std::fs::write(&p_bak_big, b"much-larger-original-A").unwrap();
    std::fs::write(&p_hot_bigger, b"larger-src-B-must-not-be-overwritten").unwrap();
    std::fs::write(&p_bak_smaller, b"tiny-bak").unwrap();

    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    cmd_resolve_conflict(
        &cfg_path,
        &ResolveConflictArgs {
            journal_id: None,
            storage: Some("hdd_archive".into()),
            path: Some("2018/*".into()),
            path_prefix: None,
            all: false,
            from: Some("nas_bak".into()),
            mode: ResolveConflictMode::UseBackup,
            suffix: "_conflict".into(),
            quarantine_to: None,
            allow_larger_src: false,
            limit: 30,
            dry_run: false,
            yes: true,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();

    // A.JPG (src < dst) was replaced with backup original; B.JPG (src > dst) was protected!
    assert_eq!(std::fs::read(&p_hot_small).unwrap(), b"much-larger-original-A");
    assert_eq!(
        std::fs::read(&p_hot_bigger).unwrap(),
        b"larger-src-B-must-not-be-overwritten"
    );
}

#[test]
fn cli_v2_target_parser_and_subcommand_inference_work() {
    let storages = vec![
        StorageConfig {
            id: "hdd_archive_f".into(),
            root: PathBuf::from(r"F:\Photos"),
            media: MediaType::Hdd,
            tier: StorageTier::Archive,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("local".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(20),
            io_workers: None,
            io_group: None,
            exclude_paths: vec![],
            remote_scan: None,
        },
        StorageConfig {
            id: "ssd_hot_j".into(),
            root: PathBuf::from(r"J:\Photos"),
            media: MediaType::Ssd,
            tier: StorageTier::Hot,
            access_mode: AccessMode::Managed,
            backup_mode: BackupMode::None,
            failure_domain: Some("local".into()),
            backup_domain: None,
            sealed: false,
            min_free_gb: None,
            volume_id: None,
            priority: Some(10),
            io_workers: None,
            io_group: None,
            exclude_paths: vec![],
            remote_scan: None,
        },
    ];

    assert_eq!(
        parse_storage_target("hdd_archive_f", &storages).unwrap(),
        ("hdd_archive_f".to_string(), None)
    );
    assert_eq!(
        parse_storage_target("hdd_archive_f:2017/2017_12_24/IMG_1044.CR2", &storages).unwrap(),
        (
            "hdd_archive_f".to_string(),
            Some("2017/2017_12_24/IMG_1044.CR2".to_string())
        )
    );
    assert_eq!(
        parse_storage_target(r"hdd_archive_f:/2017\2017_12_24/", &storages).unwrap(),
        (
            "hdd_archive_f".to_string(),
            Some("2017/2017_12_24/".to_string())
        )
    );
    // Windows drive letter must be rejected cleanly (not misread as storage ID 'F')
    assert!(parse_storage_target(r"F:\Photos\2017", &storages).is_err());
    // Unknown storage ID must fail closed
    assert!(parse_storage_target("unknown_st:2017/", &storages).is_err());

    // Subcommand prefix inference + safe short options (`-n`, `-c`, `-q`)
    let parsed = Cli::try_parse_from([
        "wingpv",
        "-q",
        "f",
        "hdd_archive_f:2017/",
        "--since",
        "2017-01-01",
        "--until",
        "2017-12-31",
        "--ext",
        "cr2",
        "-n",
    ])
    .unwrap();
    assert!(parsed.quiet);
    match parsed.command {
        Commands::Find(args) => {
            assert_eq!(args.target.as_deref(), Some("hdd_archive_f:2017/"));
            assert_eq!(args.since.as_deref(), Some("2017-01-01"));
            assert_eq!(args.until.as_deref(), Some("2017-12-31"));
            assert_eq!(args.ext.as_deref(), Some("cr2"));
            assert!(args.dry_run);
        }
        other => panic!("expected Find, got {other:?}"),
    }

    // Ambiguous prefix (`d` -> delete / duplicates / db-backup / db-restore) must fail closed
    assert!(Cli::try_parse_from(["wingpv", "d"]).is_err());

    // `-y` must NOT be accepted on `--yes` (dangerous confirmation bypass stays long-only)
    assert!(Cli::try_parse_from(["wingpv", "trash", "-y"]).is_err());
}

#[test]
fn step_c2_cli_commands_parse_and_abbreviate_cleanly() {
    // conflict (`co`)
    let c = Cli::try_parse_from(["wingpv", "co", "hdd_archive_f:2017/", "--resolve", "use-backup", "-n"])
        .unwrap();
    match c.command {
        Commands::Conflict(args) => {
            assert_eq!(args.target.as_deref(), Some("hdd_archive_f:2017/"));
            assert_eq!(args.resolve, Some(ResolveConflictMode::UseBackup));
            assert!(args.dry_run);
        }
        other => panic!("expected Conflict, got {other:?}"),
    }

    // derivatives (`der`)
    let d = Cli::try_parse_from(["wingpv", "der", "hdd_archive_f:2017/", "--candidates", "--year", "2017"])
        .unwrap();
    match d.command {
        Commands::Derivatives(args) => {
            assert_eq!(args.target.as_deref(), Some("hdd_archive_f:2017/"));
            assert!(args.candidates);
            assert_eq!(args.year, Some(2017));
        }
        other => panic!("expected Derivatives, got {other:?}"),
    }

    // duplicates (`dup`) with `--quarantine -n`
    let dup = Cli::try_parse_from(["wingpv", "dup", "hdd_archive_f", "--quarantine", "-n"]).unwrap();
    match dup.command {
        Commands::Duplicates { target, quarantine, dry_run, .. } => {
            assert_eq!(target.as_deref(), Some("hdd_archive_f"));
            assert!(quarantine);
            assert!(dry_run);
        }
        other => panic!("expected Duplicates, got {other:?}"),
    }

    // quarantine (`q`) with `--restore`
    let q = Cli::try_parse_from(["wingpv", "q", "--restore", "42", "-n"]).unwrap();
    match q.command {
        Commands::Quarantine { restore, dry_run, .. } => {
            assert_eq!(restore.as_deref(), Some("42"));
            assert!(dry_run);
        }
        other => panic!("expected Quarantine, got {other:?}"),
    }

    // quarantine (`q`) with `--trash` range/comma
    let qt = Cli::try_parse_from(["wingpv", "q", "--trash", "1-5,10", "-n"]).unwrap();
    match qt.command {
        Commands::Quarantine { trash, dry_run, .. } => {
            assert_eq!(trash.as_deref(), Some("1-5,10"));
            assert!(dry_run);
        }
        other => panic!("expected Quarantine, got {other:?}"),
    }

    // trash (`tr`) with `--put`, `--delete`, `--clean --expired`
    let tr = Cli::try_parse_from(["wingpv", "tr", "--clean", "--expired", "-n"]).unwrap();
    match tr.command {
        Commands::Trash(args) => {
            assert!(args.clean);
            assert!(args.expired);
            assert!(args.dry_run);
        }
        other => panic!("expected Trash, got {other:?}"),
    }

    // journal (`j`) with `--resolve-failed -n`
    let j = Cli::try_parse_from(["wingpv", "j", "--resolve-failed", "-n"]).unwrap();
    match j.command {
        Commands::Journal { resolve_failed, dry_run, .. } => {
            assert!(resolve_failed);
            assert!(dry_run);
        }
        other => panic!("expected Journal, got {other:?}"),
    }

    // missing (`mi`) with `--prune -n`
    let m = Cli::try_parse_from(["wingpv", "mi", "hdd_archive_f:._", "--prune", "-n"]).unwrap();
    match m.command {
        Commands::Missing { target, prune, dry_run, .. } => {
            assert_eq!(target.as_deref(), Some("hdd_archive_f:._"));
            assert!(prune);
            assert!(dry_run);
        }
        other => panic!("expected Missing, got {other:?}"),
    }

    // Step C-3: import (`im`, unambiguous after Step C-5) & backup (`ba`) with merged options
    let im = Cli::try_parse_from([
        "wingpv",
        "im",
        r"L:\DCIM",
        "--to",
        "ssd_hot_j",
        "--event",
        "Tsuiki",
        "--layout",
        "YYYY-MM-DD",
        "--no-camera-dir",
        "--no-sidecars",
        "--workers",
        "8",
        "-n",
    ])
    .unwrap();
    match im.command {
        Commands::Import(args) => {
            assert_eq!(args.to.as_deref(), Some("ssd_hot_j"));
            assert_eq!(args.event.as_deref(), Some("Tsuiki"));
            assert_eq!(args.layout, "YYYY-MM-DD");
            assert!(args.no_camera_dir);
            assert!(args.no_sidecars);
            assert_eq!(args.workers, Some(8));
            assert!(args.dry_run);
        }
        other => panic!("expected Import, got {other:?}"),
    }

    let ba = Cli::try_parse_from([
        "wingpv",
        "ba",
        "ssd_hot_j:2026/",
        "--to",
        "nas_backup",
        "--skip-exported",
        "--no-sidecars",
        "--limit",
        "100",
        "--cooldown-every",
        "50",
        "--cooldown-secs",
        "5",
        "-n",
    ])
    .unwrap();
    match ba.command {
        Commands::Backup(args) => {
            assert_eq!(args.target.as_deref(), Some("ssd_hot_j:2026/"));
            assert_eq!(args.to.as_deref(), Some("nas_backup"));
            assert!(args.skip_exported);
            assert!(args.no_sidecars);
            assert_eq!(args.limit, 100);
            assert_eq!(args.cooldown_every, 50);
            assert_eq!(args.cooldown_secs, 5);
            assert!(args.dry_run);
        }
        other => panic!("expected Backup, got {other:?}"),
    }

    // Batch A: duplicates supports `<storage>:<path>` + `--path`, and redundant `--storage`/`--from` are removed
    let dup_p = Cli::try_parse_from([
        "wingpv",
        "dup",
        "hdd_archive_f:2017/",
        "--path",
        "2017_05",
        "--quarantine",
        "-n",
    ])
    .unwrap();
    match dup_p.command {
        Commands::Duplicates {
            target,
            path,
            quarantine,
            dry_run,
            ..
        } => {
            assert_eq!(target.as_deref(), Some("hdd_archive_f:2017/"));
            assert_eq!(path.as_deref(), Some("2017_05"));
            assert!(quarantine);
            assert!(dry_run);
        }
        other => panic!("expected Duplicates, got {other:?}"),
    }
    assert!(Cli::try_parse_from(["wingpv", "dup", "--storage", "hdd_archive_f"]).is_err());
    assert!(Cli::try_parse_from(["wingpv", "scan", "--storage", "hdd_archive_f"]).is_err());
    assert!(Cli::try_parse_from(["wingpv", "backup", "--from", "ssd_hot_j"]).is_err());

    // Removed redundant commands must be rejected cleanly
    assert!(Cli::try_parse_from(["wingpv", "ingest", r"L:\DCIM"]).is_err());
    assert!(Cli::try_parse_from(["wingpv", "sync-backup", "--to", "nas"]).is_err());

    // Step C-4: stats nested subcommands (`storage` / `gear` / `photos`) + abbreviations
    let st_summary = Cli::try_parse_from(["wingpv", "stats", "--percent"]).unwrap();
    match st_summary.command {
        Commands::Stats(args) => {
            assert!(args.subcommand.is_none());
            assert!(args.percent);
        }
        other => panic!("expected Stats, got {other:?}"),
    }

    let st_storage = Cli::try_parse_from([
        "wingpv",
        "stats",
        "s",
        "--coverage",
        "--coverage-metric",
        "bytes",
        "--export-svg",
        "cov.svg",
    ])
    .unwrap();
    match st_storage.command {
        Commands::Stats(args) => match args.subcommand {
            Some(StatsSubcommand::Storage {
                coverage,
                coverage_metric,
                export_svg,
                ..
            }) => {
                assert!(coverage);
                assert_eq!(coverage_metric, CoverageMetric::Bytes);
                assert_eq!(export_svg.as_deref(), Some(Path::new("cov.svg")));
            }
            other => panic!("expected StatsSubcommand::Storage, got {other:?}"),
        },
        other => panic!("expected Stats, got {other:?}"),
    }

    let st_gear = Cli::try_parse_from([
        "wingpv",
        "stats",
        "g",
        "--history",
        "--cost",
        "--split-extenders",
        "--year",
        "2025",
        "--export-svg",
        "gear.svg",
    ])
    .unwrap();
    match st_gear.command {
        Commands::Stats(args) => {
            assert_eq!(args.year.as_deref(), Some("2025"));
            match args.subcommand {
                Some(StatsSubcommand::Gear {
                    history,
                    cost,
                    split_extenders,
                    export_svg,
                    ..
                }) => {
                    assert!(history);
                    assert!(cost);
                    assert!(split_extenders);
                    assert_eq!(export_svg.as_deref(), Some(Path::new("gear.svg")));
                }
                other => panic!("expected StatsSubcommand::Gear, got {other:?}"),
            }
        }
        other => panic!("expected Stats, got {other:?}"),
    }

    let st_photos = Cli::try_parse_from([
        "wingpv",
        "stats",
        "p",
        "--by-year",
        "--focal",
        "--35mm",
        "--camera",
        "R5",
    ])
    .unwrap();
    match st_photos.command {
        Commands::Stats(args) => {
            assert_eq!(args.camera.as_deref(), Some("R5"));
            match args.subcommand {
                Some(StatsSubcommand::Photos {
                    by_year,
                    focal,
                    focal_35mm,
                }) => {
                    assert!(by_year);
                    assert!(focal);
                    assert!(focal_35mm);
                }
                other => panic!("expected StatsSubcommand::Photos, got {other:?}"),
            }
        }
        other => panic!("expected Stats, got {other:?}"),
    }

    // Step C-5: db & manifest nested subcommands + abbreviations
    let db_init = Cli::try_parse_from(["wingpv", "db", "i", "--write-config"]).unwrap();
    match db_init.command {
        Commands::Db(args) => match args.subcommand {
            DbSubcommand::Init { write_config } => assert!(write_config),
            other => panic!("expected DbSubcommand::Init, got {other:?}"),
        },
        other => panic!("expected Db, got {other:?}"),
    }

    let db_norm = Cli::try_parse_from(["wingpv", "db", "n", "-n"]).unwrap();
    match db_norm.command {
        Commands::Db(args) => match args.subcommand {
            DbSubcommand::NormalizeLenses { dry_run } => assert!(dry_run),
            other => panic!("expected DbSubcommand::NormalizeLenses, got {other:?}"),
        },
        other => panic!("expected Db, got {other:?}"),
    }

    let man_imp =
        Cli::try_parse_from(["wingpv", "man", "i", "-", "--storage", "nas_backup"]).unwrap();
    match man_imp.command {
        Commands::Manifest(args) => match args.subcommand {
            ManifestSubcommand::Import { input, storage } => {
                assert_eq!(input, PathBuf::from("-"));
                assert_eq!(storage.as_deref(), Some("nas_backup"));
            }
            other => panic!("expected ManifestSubcommand::Import, got {other:?}"),
        },
        other => panic!("expected Manifest, got {other:?}"),
    }

    // Old flat maintenance commands must be rejected cleanly
    assert!(Cli::try_parse_from(["wingpv", "init"]).is_err());
    assert!(Cli::try_parse_from(["wingpv", "status"]).is_err());
    assert!(Cli::try_parse_from(["wingpv", "import-manifest", "-"]).is_err());
}

#[test]
fn derivatives_unlink_restores_independent_original_asset() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    Database::create_new(&db_path).unwrap();
    let root = dir.path().join("hot");
    std::fs::create_dir_all(&root).unwrap();

    let cfg_path = dir.path().join("wing-photovault.toml");
    let toml_text = format!(
        r#"[general]
db_path = "{}"
[host]
id = "host1"
name = "Host 1"
[[storages]]
id = "hot"
root = "{}"
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
"#,
        db_path.to_string_lossy().replace('\\', "/"),
        root.to_string_lossy().replace('\\', "/")
    );
    std::fs::write(&cfg_path, toml_text).unwrap();

    let p_raw = root.join("IMG_0001.CR3");
    std::fs::write(&p_raw, b"raw-bytes-original").unwrap();

    // Seed RAW with captured_at via manifest import so link_derivative_jpegs sees it
    let manifest1 = dir.path().join("m1.jsonl");
    let rec_raw = ScanManifestRecord {
        storage_id: "hot".into(),
        rel_path: "IMG_0001.CR3".into(),
        file_name: "IMG_0001.CR3".into(),
        file_stem: "IMG_0001".into(),
        ext: ".cr3".into(),
        byte_size: 18,
        mtime_ns: 1_700_000_000,
        ctime_ns: None,
        media_kind: MediaKind::Raw,
        format: "cr3".into(),
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: "a".repeat(64),
        partial_hash: None,
        metadata: Some(ExtractedMetadata {
            extractor: "native-exif".into(),
            captured_at: Some("2025-05-01T10:00:00".into()),
            camera_model: Some("Canon EOS R5".into()),
            ..Default::default()
        }),
    };
    std::fs::write(&manifest1, format!("{}\n", serde_json::to_string(&rec_raw).unwrap()))
        .unwrap();
    cmd_import_manifest(&cfg_path, &manifest1, Some("hot"), true, OutputFormat::Json).unwrap();

    let db = Database::open_read_only(&db_path).unwrap();
    let raw_asset_id = db
        .get_file_conflict_detail("hot", "IMG_0001.CR3")
        .unwrap()
        .unwrap()
        .asset_id
        .unwrap();
    drop(db);

    // Add a WPV_<ASSETID>_ derivative JPEG with matching captured_at and link it
    let jpg_name = format!("WPV_{raw_asset_id:06}_IMG_0001.JPG");
    let jpg_stem = format!("WPV_{raw_asset_id:06}_IMG_0001");
    let p_jpg = root.join(&jpg_name);
    std::fs::write(&p_jpg, b"exported-jpeg-bytes").unwrap();
    let rec_jpg = ScanManifestRecord {
        storage_id: "hot".into(),
        rel_path: jpg_name.clone(),
        file_name: jpg_name.clone(),
        file_stem: jpg_stem,
        ext: ".jpg".into(),
        byte_size: 19,
        mtime_ns: 1_700_000_001,
        ctime_ns: None,
        media_kind: MediaKind::Image,
        format: "jpeg".into(),
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: "b".repeat(64),
        partial_hash: None,
        metadata: Some(ExtractedMetadata {
            extractor: "native-exif".into(),
            captured_at: Some("2025-05-01T10:00:00".into()),
            camera_model: Some("Canon EOS R5".into()),
            ..Default::default()
        }),
    };
    let manifest2 = dir.path().join("m2.jsonl");
    std::fs::write(&manifest2, format!("{}\n", serde_json::to_string(&rec_jpg).unwrap()))
        .unwrap();
    cmd_import_manifest(&cfg_path, &manifest2, Some("hot"), true, OutputFormat::Json).unwrap();

    let mut db = Database::open(&db_path).unwrap();
    let link_rep = db
        .link_derivative_jpegs(&DerivativeLinkOptions {
            dry_run: false,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(link_rep.linked_files, 1);
    let linked = db
        .get_file_conflict_detail("hot", &jpg_name)
        .unwrap()
        .unwrap();
    assert_eq!(linked.role, "exported");
    assert_eq!(linked.asset_id, Some(raw_asset_id));
    drop(db);

    // 1. Dry-run unlink must not mutate DB
    cmd_derivatives_unlink(
        &cfg_path,
        Some("hot"),
        Some(&jpg_name),
        None,
        false,
        true,
        true,
        OutputFormat::Json,
    )
    .unwrap();
    let db = Database::open_read_only(&db_path).unwrap();
    let after_dry = db
        .get_file_conflict_detail("hot", &jpg_name)
        .unwrap()
        .unwrap();
    assert_eq!(after_dry.role, "exported");
    assert_eq!(after_dry.asset_id, Some(raw_asset_id));
    drop(db);

    // 2. Apply unlink: role becomes 'original' under a new independent asset_id
    cmd_derivatives_unlink(
        &cfg_path,
        Some("hot"),
        Some(&jpg_name),
        None,
        false,
        false,
        true,
        OutputFormat::Json,
    )
    .unwrap();
    let db = Database::open_read_only(&db_path).unwrap();
    let after_unlink = db
        .get_file_conflict_detail("hot", &jpg_name)
        .unwrap()
        .unwrap();
    assert_eq!(after_unlink.role, "original");
    assert!(after_unlink.asset_id.is_some());
    assert_ne!(after_unlink.asset_id, Some(raw_asset_id));
    // Disk files untouched
    assert!(p_raw.is_file());
    assert!(p_jpg.is_file());
}

#[test]
fn codex_review_regressions_prefix_limits_and_journal_isolation() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    Database::create_new(&db_path).unwrap();
    let hot_root = dir.path().join("hot");
    std::fs::create_dir_all(hot_root.join("2017")).unwrap();
    std::fs::create_dir_all(hot_root.join("old/2017")).unwrap();
    std::fs::create_dir_all(hot_root.join("20170")).unwrap();

    let p_in = hot_root.join("2017/a.jpg");
    let p_nested = hot_root.join("old/2017/b.jpg");
    let p_sibling = hot_root.join("20170/c.jpg");
    std::fs::write(&p_in, b"file-a-2017").unwrap();
    std::fs::write(&p_nested, b"file-b-old-2017").unwrap();
    std::fs::write(&p_sibling, b"file-c-20170").unwrap();

    let cfg_path = dir.path().join("wing-photovault.toml");
    let toml_text = format!(
        r#"[general]
db_path = "{}"
[host]
id = "host1"
name = "Host 1"
[[storages]]
id = "hot_test"
root = "{}"
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
"#,
        db_path.to_string_lossy().replace('\\', "/"),
        hot_root.to_string_lossy().replace('\\', "/")
    );
    std::fs::write(&cfg_path, toml_text).unwrap();

    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    // Regression #3: `path_prefix` ("2017/") MUST only match `2017/a.jpg`,
    // NEVER `old/2017/b.jpg` or `20170/c.jpg`.
    let db = Database::open_read_only(&db_path).unwrap();
    let prefix_rows = db
        .find(&FindFilter {
            storage_id: Some("hot_test".into()),
            path_prefix: Some("2017/".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(prefix_rows.len(), 1);
    assert_eq!(prefix_rows[0].rel_path, "2017/a.jpg");

    // Regression #5: `find` with `limit: Some(0)` or `None` returns ALL 3 rows (not 1),
    // and negative `--limit -1` is rejected by clap.
    let all_zero = db
        .find(&FindFilter {
            limit: Some(0),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all_zero.len(), 3);
    assert!(Cli::try_parse_from(["wingpv", "find", "--limit", "-1"]).is_err());
    drop(db);

    // Regression #4: `missing --prune --limit 1` deletes at most 1 of 3 missing records
    std::fs::remove_file(&p_in).unwrap();
    std::fs::remove_file(&p_nested).unwrap();
    std::fs::remove_file(&p_sibling).unwrap();
    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: false,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    cmd_prune_missing(
        &cfg_path,
        wing_photovault_db::PruneMissingFilter {
            storage_id: Some("hot_test".into()),
            include_unverified: true,
            max_delete: Some(1),
            sample_limit: Some(1),
            ..Default::default()
        },
        false,
        false,
        OutputFormat::Json,
    )
    .unwrap();
    let db = Database::open_read_only(&db_path).unwrap();
    let remaining_missing = db
        .find(&FindFilter {
            presence: Some("missing".into()),
            limit: None,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(remaining_missing.len(), 2);
    drop(db);

    // Regression #1: `journal --ack <ID>` MUST NOT reconcile unrelated `planned` entries
    let db = Database::open(&db_path).unwrap();
    let planned_id = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "g-planned".into(),
            op_type: JournalOpType::Backup,
            state: JournalState::Planned,
            host_id: Some("host1".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("hot_test".into()),
            src_rel_path: Some("2017/a.jpg".into()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: None,
        })
        .unwrap();
    let failed_id = db
        .insert_journal_entry(&JournalEntryInput {
            op_group_id: "g-failed".into(),
            op_type: JournalOpType::Backup,
            state: JournalState::Failed,
            host_id: Some("host1".into()),
            asset_id: None,
            file_id: None,
            src_storage_id: Some("hot_test".into()),
            src_rel_path: Some("2017/b.jpg".into()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: None,
            expected_hash: None,
            actual_hash: None,
            byte_size: None,
            error_message: Some("simulated error".into()),
        })
        .unwrap();
    drop(db);

    cmd_recover(
        &cfg_path,
        RecoverOpts {
            reconcile_incomplete: false,
            cleanup_tmp: false,
            storage_filter: None,
            min_age_mins: 30,
            limit: None,
            resolve_failed: false,
            ack_ids: &[failed_id.to_string()],
            ignore_ids: &[],
            reason: Some("acked only failed_id"),
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();

    let db = Database::open_read_only(&db_path).unwrap();
    assert_eq!(
        db.get_journal_entry(failed_id).unwrap().unwrap().state,
        "resolved"
    );
    // Unrelated `planned` entry MUST remain untouched!
    assert_eq!(
        db.get_journal_entry(planned_id).unwrap().unwrap().state,
        "planned"
    );
}

#[test]
fn sharded_backup_domain_sealed_target_and_restore_work() {
    let dir = tempfile::tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    let dst_restore_root = dir.path().join("restored");
    let nas1_root = dir.path().join("nas1_sealed");
    let nas2_root = dir.path().join("nas2_active");
    std::fs::create_dir_all(hot_root.join("2024")).unwrap();
    std::fs::create_dir_all(hot_root.join("2025/event_a")).unwrap();
    std::fs::create_dir_all(hot_root.join("2025/event_b")).unwrap();
    std::fs::create_dir_all(&dst_restore_root).unwrap();
    std::fs::create_dir_all(nas1_root.join("2024")).unwrap();
    std::fs::create_dir_all(&nas2_root).unwrap();

    let p2024 = hot_root.join("2024/OLD_0001.JPG");
    let p2025a = hot_root.join("2025/event_a/NEW_0001.JPG");
    let p2025b = hot_root.join("2025/event_b/NEW_0002.JPG");
    std::fs::write(&p2024, b"old-2024-photo-bytes").unwrap();
    std::fs::write(&p2025a, b"new-2025-event-a-bytes").unwrap();
    std::fs::write(&p2025b, b"new-2025-event-b-bytes").unwrap();
    // Pre-existing backup on sealed nas1
    std::fs::write(nas1_root.join("2024/OLD_0001.JPG"), b"old-2024-photo-bytes").unwrap();

    let db_path = dir.path().join("shard_test.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let toml_text = format!(
        r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "hdd_restore"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd"

[[storages]]
id = "nas_1"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
backup_domain = "nas_main"
sealed = true

[[storages]]
id = "nas_2"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-2"
backup_domain = "nas_main"
sealed = false
"#,
        db_path.display(),
        dir.path().join("logs").display(),
        hot_root.display(),
        dst_restore_root.display(),
        nas1_root.display(),
        nas2_root.display(),
    );
    std::fs::write(&cfg_path, toml_text).unwrap();

    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host("host1", "Host 1", "windows").unwrap();
    for s in &cfg.storages {
        db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
    }
    let h2024 = hash_file(&p2024, HashAlgorithm::Blake3, false).unwrap().hash_hex;
    let h2025a = hash_file(&p2025a, HashAlgorithm::Blake3, false).unwrap().hash_hex;
    let h2025b = hash_file(&p2025b, HashAlgorithm::Blake3, false).unwrap().hash_hex;

    let mk = |st: &str, rel: &str, h: &str, sz: u64, role: FileRole| UpsertFileInput {
        storage_id: st.into(),
        rel_path: rel.into(),
        file_name: rel.rsplit('/').next().unwrap_or(rel).into(),
        file_stem: "IMG".into(),
        ext: "jpg".into(),
        byte_size: sz,
        mtime_ns: 100,
        ctime_ns: None,
        media_kind: MediaKind::Image,
        format: "jpeg".into(),
        role,
        hash_algo: HashAlgorithm::Blake3,
        hash_hex: h.into(),
        partial_hash: None,
        metadata: None,
    };
    let r1 = db.start_scan_run("ssd_hot", "full").unwrap();
    db.upsert_scanned_batch(
        &[
            mk("ssd_hot", "2024/OLD_0001.JPG", &h2024, 20, FileRole::Original),
            mk("ssd_hot", "2025/event_a/NEW_0001.JPG", &h2025a, 22, FileRole::Original),
            mk("ssd_hot", "2025/event_b/NEW_0002.JPG", &h2025b, 22, FileRole::Original),
        ],
        r1,
    )
    .unwrap();
    let r2 = db.start_scan_run("nas_1", "full").unwrap();
    db.upsert_scanned_batch(
        &[mk("nas_1", "2024/OLD_0001.JPG", &h2024, 20, FileRole::Backup)],
        r2,
    )
    .unwrap();
    let orig_asset_id = db
        .find(&FindFilter {
            storage_id: Some("ssd_hot".into()),
            path_contains: Some("OLD_0001".into()),
            ..Default::default()
        })
        .unwrap()[0]
        .asset_id;
    drop(db);

    // 1. Explicit `--to nas_1` (sealed = true) MUST fail closed!
    let sealed_args = BackupArgs {
        target: None,
        path_contains: None,
        path_regex: None,
        to: Some("nas_1".into()),
        restore: None,
        date: None,
        since: None,
        until: None,
        skip_exported: false,
        no_sidecars: false,
        limit: 0,
        cooldown_every: 0,
        cooldown_secs: 0,
        ac_power_only: false,
        yes: true,
        dry_run: false,
    };
    assert!(cmd_backup(&cfg_path, &sealed_args, true, OutputFormat::Json).is_err());

    // 2. Folder-targeted priority backup `ssd_hot:2025/event_a` copies ONLY event_a to nas_2
    //    and NEVER re-copies 2024/OLD_0001.JPG (already in backup_domain = "nas_main" via nas_1)!
    let target_args = BackupArgs {
        target: Some("ssd_hot:2025/event_a".into()),
        path_contains: None,
        path_regex: None,
        to: None,
        restore: None,
        date: None,
        since: None,
        until: None,
        skip_exported: false,
        no_sidecars: false,
        limit: 0,
        cooldown_every: 0,
        cooldown_secs: 0,
        ac_power_only: false,
        yes: true,
        dry_run: false,
    };
    cmd_backup(&cfg_path, &target_args, true, OutputFormat::Json).unwrap();
    assert!(nas2_root.join("2025/event_a/NEW_0001.JPG").is_file());
    assert!(!nas2_root.join("2025/event_b/NEW_0002.JPG").exists());
    assert!(!nas2_root.join("2024/OLD_0001.JPG").exists());

    // 3. Full backup copies remaining 2025/event_b to nas_2, still skipping 2024/OLD_0001.JPG!
    let full_args = BackupArgs {
        target: None,
        path_contains: None,
        path_regex: None,
        to: None,
        restore: None,
        date: None,
        since: None,
        until: None,
        skip_exported: false,
        no_sidecars: false,
        limit: 0,
        cooldown_every: 0,
        cooldown_secs: 0,
        ac_power_only: false,
        yes: true,
        dry_run: false,
    };
    cmd_backup(&cfg_path, &full_args, true, OutputFormat::Json).unwrap();
    assert!(nas2_root.join("2025/event_b/NEW_0002.JPG").is_file());
    assert!(!nas2_root.join("2024/OLD_0001.JPG").exists());

    // 4. Stats count nas_1 + nas_2 as ONE logical backup_domain ("nas_main") covering all 3 contents!
    let db = Database::open_read_only(&db_path).unwrap();
    let st = db.stats().unwrap();
    assert_eq!(st.backed_up_contents, 3);
    assert_eq!(st.backed_up_2plus_domains, 0);
    assert_eq!(st.by_backup_domain.len(), 1);
    assert_eq!(st.by_backup_domain[0].label, "nas_main");
    assert_eq!(st.by_backup_domain[0].count, 3);
    drop(db);

    // 5. `backup --restore nas_1:2024/ --to hdd_restore` restores from sealed nas_1 preserving Asset ID!
    let restore_args = BackupArgs {
        target: None,
        path_contains: None,
        path_regex: None,
        to: Some("hdd_restore".into()),
        restore: Some("nas_1:2024/".into()),
        date: None,
        since: None,
        until: None,
        skip_exported: false,
        no_sidecars: false,
        limit: 0,
        cooldown_every: 0,
        cooldown_secs: 0,
        ac_power_only: false,
        yes: true,
        dry_run: false,
    };
    cmd_backup(&cfg_path, &restore_args, true, OutputFormat::Json).unwrap();
    assert!(dst_restore_root.join("2024/OLD_0001.JPG").is_file());
    assert!(nas1_root.join("2024/OLD_0001.JPG").is_file());

    let db = Database::open_read_only(&db_path).unwrap();
    let restored_rows = db
        .find(&FindFilter {
            storage_id: Some("hdd_restore".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(restored_rows.len(), 1);
    assert_eq!(restored_rows[0].rel_path, "2024/OLD_0001.JPG");
    assert_eq!(restored_rows[0].asset_id, orig_asset_id);
    assert_eq!(restored_rows[0].role, "original");
}

#[test]
fn conflict_diagnose_and_resolve_quarantine_trash_work() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("ssd_hot");
    let nas_root = dir.path().join("nas_bak");
    std::fs::create_dir_all(hot_root.join("2011/09")).unwrap();
    std::fs::create_dir_all(nas_root.join("2011/09")).unwrap();

    // 1) Corrupt (all-zero) CR2 on ssd_hot vs valid CR2 header on nas_bak (same byte size!)
    let corrupt_cr2 = vec![0u8; 256];
    let mut valid_cr2 = vec![0x42u8; 256];
    valid_cr2[..12].copy_from_slice(b"II*\0\x10\0\0\0CR\x02\0");
    let p_hot_cr2 = hot_root.join("2011/09/_MG_3822.CR2");
    let p_nas_cr2 = nas_root.join("2011/09/_MG_3822.CR2");
    std::fs::write(&p_hot_cr2, &corrupt_cr2).unwrap();
    std::fs::write(&p_nas_cr2, &valid_cr2).unwrap();

    // 2) Two valid but differing JPEGs on ssd_hot vs nas_bak
    let mut jpg_a = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    jpg_a.extend_from_slice(&[0x11u8; 64]);
    jpg_a.extend_from_slice(&[0xFF, 0xD9]);
    let mut jpg_b = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    jpg_b.extend_from_slice(&[0x22u8; 64]);
    jpg_b.extend_from_slice(&[0xFF, 0xD9]);
    let p_hot_jpg = hot_root.join("2011/09/IMG_0001.JPG");
    let p_nas_jpg = nas_root.join("2011/09/IMG_0001.JPG");
    std::fs::write(&p_hot_jpg, &jpg_a).unwrap();
    std::fs::write(&p_nas_jpg, &jpg_b).unwrap();

    let db_path = dir.path().join("vault.sqlite");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let toml_text = format!(
        r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "nas_bak"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
"#,
        db_path.display(),
        dir.path().join("logs").display(),
        hot_root.display(),
        nas_root.display(),
    );
    std::fs::write(&cfg_path, toml_text).unwrap();

    let cfg = Config::load(&cfg_path).unwrap();
    let mut db = Database::open(&db_path).unwrap();
    db.upsert_host("host1", "Host 1", "windows").unwrap();
    for s in &cfg.storages {
        db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
    }
    let upsert_one = |db: &mut Database, storage_id: &str, rel_path: &str, path: &Path, ext: &str, fmt: &str| {
        let h = hash_file(path, HashAlgorithm::Blake3, false).unwrap().hash_hex;
        let meta = std::fs::metadata(path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let rec = UpsertFileInput {
            storage_id: storage_id.into(),
            rel_path: rel_path.into(),
            file_name: name,
            file_stem: stem,
            ext: ext.into(),
            byte_size: meta.len(),
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: fmt.into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h,
            partial_hash: None,
            metadata: None,
        };
        let run_id = db.start_scan_run(storage_id, "full").unwrap();
        db.upsert_scanned_batch(&[rec], run_id).unwrap();
    };
    upsert_one(&mut db, "ssd_hot", "2011/09/_MG_3822.CR2", &p_hot_cr2, "cr2", "cr2");
    upsert_one(&mut db, "nas_bak", "2011/09/_MG_3822.CR2", &p_nas_cr2, "cr2", "cr2");
    upsert_one(&mut db, "ssd_hot", "2011/09/IMG_0001.JPG", &p_hot_jpg, "jpg", "jpeg");
    upsert_one(&mut db, "nas_bak", "2011/09/IMG_0001.JPG", &p_nas_jpg, "jpg", "jpeg");

    // 1. Diagnose verifies CR2 is SRC CORRUPT with first_diff_offset == Some(0),
    //    and JPG is BOTH VALID (DIFF).
    let pairs = db.list_same_path_conflicts("ssd_hot", "nas_bak", None).unwrap();
    assert_eq!(pairs.len(), 2);
    let cr2_pair = pairs.iter().find(|(s, _)| s.rel_path.ends_with(".CR2")).unwrap();
    let cr2_diag = diagnose_conflict_pair(&cfg, &cr2_pair.0, &cr2_pair.1);
    assert_eq!(cr2_diag.verdict, "SRC CORRUPT");
    assert_eq!(cr2_diag.first_diff_offset, Some(0));

    let jpg_pair = pairs.iter().find(|(s, _)| s.rel_path.ends_with(".JPG")).unwrap();
    let jpg_diag = diagnose_conflict_pair(&cfg, &jpg_pair.0, &jpg_pair.1);
    assert_eq!(jpg_diag.verdict, "BOTH VALID (DIFF)");
    drop(db);

    // 1b. `--resolve use-backup` rejects same storage (`--backup ssd_hot`) Fail Closed,
    //     and auto-infers unique conflicting backup (`nas_bak`) when `--backup` is omitted.
    let same_storage_use_backup = ConflictArgs {
        target: Some("ssd_hot:2011/09/_MG_3822.CR2".into()),
        list: false,
        backup: Some("ssd_hot".into()),
        diagnose: false,
        only_corrupt: false,
        allow_last_copy: false,
        resolve: Some(ResolveConflictMode::UseBackup),
        journal_id: None,
        quarantine_dir: None,
        allow_larger_src: false,
        suffix: "local".into(),
        yes: true,
        dry_run: true,
        limit: 100,
    };
    assert!(cmd_conflict(&cfg_path, &same_storage_use_backup, true, OutputFormat::Json).is_err());

    let auto_backup_dry_run = ConflictArgs {
        backup: None,
        ..same_storage_use_backup
    };
    cmd_conflict(&cfg_path, &auto_backup_dry_run, true, OutputFormat::Json).unwrap();

    // 2. `--resolve trash --only-corrupt` fails closed without `--allow-last-copy`
    let trash_no_flag = ConflictArgs {
        target: Some("ssd_hot:2011/09".into()),
        list: false,
        backup: Some("nas_bak".into()),
        diagnose: false,
        only_corrupt: true,
        allow_last_copy: false,
        resolve: Some(ResolveConflictMode::Trash),
        journal_id: None,
        quarantine_dir: None,
        allow_larger_src: false,
        suffix: "local".into(),
        yes: true,
        dry_run: false,
        limit: 100,
    };
    assert!(cmd_conflict(&cfg_path, &trash_no_flag, true, OutputFormat::Json).is_err());
    assert!(p_hot_cr2.is_file());

    // 3. With `--allow-last-copy --yes`, ONLY corrupt CR2 is moved to `.wing-photovault-trash/`!
    let mut trash_ok = trash_no_flag;
    trash_ok.allow_last_copy = true;
    cmd_conflict(&cfg_path, &trash_ok, true, OutputFormat::Json).unwrap();
    assert!(!p_hot_cr2.exists());
    assert!(p_nas_cr2.is_file());
    assert!(p_hot_jpg.is_file());
    assert!(hot_root.join(TRASH_DIR_NAME).is_dir());

    // 4. `--resolve quarantine --allow-last-copy --yes` moves remaining JPG to `.wing-photovault-quarantine/`
    let quarantine_args = ConflictArgs {
        target: Some("ssd_hot:2011/09/IMG_0001.JPG".into()),
        list: false,
        backup: Some("nas_bak".into()),
        diagnose: false,
        only_corrupt: false,
        allow_last_copy: true,
        resolve: Some(ResolveConflictMode::Quarantine),
        journal_id: None,
        quarantine_dir: None,
        allow_larger_src: false,
        suffix: "local".into(),
        yes: true,
        dry_run: false,
        limit: 100,
    };
    cmd_conflict(&cfg_path, &quarantine_args, true, OutputFormat::Json).unwrap();
    assert!(!p_hot_jpg.exists());
    assert!(p_nas_jpg.is_file());
    assert!(hot_root.join(QUARANTINE_DIR_NAME).is_dir());

    let db = Database::open_read_only(&db_path).unwrap();
    assert_eq!(
        db.list_trash_records(true, false, "2026-01-01T00:00:00Z", Some(100))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(db.list_quarantine_records(true, Some(100)).unwrap().len(), 1);
}

#[test]
fn tier_based_move_demote_promote_and_backup_restore_work() {
    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("ssd_hot");
    let warm_root = dir.path().join("ssd_warm");
    let arch_root = dir.path().join("hdd_archive");
    let nas_root = dir.path().join("nas_bak");
    std::fs::create_dir_all(hot_root.join("2024/2024_06_15")).unwrap();
    std::fs::create_dir_all(hot_root.join("2025/2025_03_01")).unwrap();
    std::fs::create_dir_all(&warm_root).unwrap();
    std::fs::create_dir_all(&arch_root).unwrap();
    std::fs::create_dir_all(nas_root.join("2024/2024_06_15")).unwrap();
    std::fs::create_dir_all(nas_root.join("2025/2025_03_01")).unwrap();

    let p2024_hot = hot_root.join("2024/2024_06_15/IMG_2024.JPG");
    let p2024_nas = nas_root.join("2024/2024_06_15/IMG_2024.JPG");
    let p2025_hot = hot_root.join("2025/2025_03_01/IMG_2025.JPG");
    let p2025_nas = nas_root.join("2025/2025_03_01/IMG_2025.JPG");
    std::fs::write(&p2024_hot, b"photo-2024-06-15-payload").unwrap();
    std::fs::write(&p2024_nas, b"photo-2024-06-15-payload").unwrap();
    std::fs::write(&p2025_hot, b"photo-2025-03-01-payload").unwrap();
    std::fs::write(&p2025_nas, b"photo-2025-03-01-payload").unwrap();

    let db_path = dir.path().join("vault.sqlite");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let toml_text = format!(
        r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 100

[[storages]]
id = "ssd_warm"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 70

[[storages]]
id = "hdd_archive"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd"
priority = 30

[[storages]]
id = "nas_bak"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
"#,
        db_path.display(),
        dir.path().join("logs").display(),
        hot_root.display(),
        warm_root.display(),
        arch_root.display(),
        nas_root.display(),
    );
    std::fs::write(&cfg_path, toml_text).unwrap();

    let cfg = Config::load(&cfg_path).unwrap();
    let mut db = Database::open(&db_path).unwrap();
    db.upsert_host("host1", "Host 1", "windows").unwrap();
    for s in &cfg.storages {
        db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
    }
    let add = |db: &mut Database, st: &str, rel: &str, p: &Path, cap: &str| {
        let h = hash_file(p, HashAlgorithm::Blake3, false).unwrap().hash_hex;
        let meta = std::fs::metadata(p).unwrap();
        let rec = UpsertFileInput {
            storage_id: st.into(),
            rel_path: rel.into(),
            file_name: p.file_name().unwrap().to_string_lossy().into_owned(),
            file_stem: p.file_stem().unwrap().to_string_lossy().into_owned(),
            ext: "jpg".into(),
            byte_size: meta.len(),
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: if st == "nas_bak" { FileRole::Backup } else { FileRole::Original },
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h,
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "fixture".into(),
                captured_at: Some(cap.into()),
                ..Default::default()
            }),
        };
        let r = db.start_scan_run(st, "full").unwrap();
        db.upsert_scanned_batch(&[rec], r).unwrap();
    };
    add(&mut db, "ssd_hot", "2024/2024_06_15/IMG_2024.JPG", &p2024_hot, "2024-06-15T10:00:00");
    add(&mut db, "nas_bak", "2024/2024_06_15/IMG_2024.JPG", &p2024_nas, "2024-06-15T10:00:00");
    add(&mut db, "ssd_hot", "2025/2025_03_01/IMG_2025.JPG", &p2025_hot, "2025-03-01T12:00:00");
    add(&mut db, "nas_bak", "2025/2025_03_01/IMG_2025.JPG", &p2025_nas, "2025-03-01T12:00:00");
    let asset_2024 = db
        .find(&FindFilter {
            storage_id: Some("ssd_hot".into()),
            path_contains: Some("IMG_2024".into()),
            ..Default::default()
        })
        .unwrap()[0]
        .asset_id;
    drop(db);

    // 1. Cross-tier list (`move -l --date 2024-06-15`) works without specifying a storage
    let list_args = MoveArgs {
        src_target: None,
        dst_storage: None,
        to: None,
        demote: None,
        list_folders: true,
        year: None,
        date: Some("2024-06-15".into()),
        since: None,
        until: None,
        older_than_days: None,
        free: None,
        free_gb: None,
        cascade: false,
        evict_backed_archive: false,
        allow_unbacked: false,
        include_pinned: false,
        workers: Some(1),
        yes: true,
        dry_run: false,
    };
    cmd_move_dispatch(&cfg_path, &list_args, true, OutputFormat::Json).unwrap();

    // 2. Date-only tier move (`move --date 2024-06-15 --to archive`) moves IMG_2024 from ssd_hot -> hdd_archive
    let to_archive_args = MoveArgs {
        to: Some("archive".into()),
        list_folders: false,
        ..list_args
    };
    cmd_move_dispatch(&cfg_path, &to_archive_args, true, OutputFormat::Json).unwrap();
    assert!(!p2024_hot.exists());
    assert!(arch_root.join("2024/2024_06_15/IMG_2024.JPG").is_file());
    assert!(p2025_hot.is_file());

    // 3. `--demote 1` on `hot` for `--year 2025` moves IMG_2025 from ssd_hot -> ssd_warm
    let demote_args = MoveArgs {
        src_target: Some("hot".into()),
        dst_storage: None,
        to: None,
        demote: Some(1),
        list_folders: false,
        year: Some("2025".into()),
        date: None,
        since: None,
        until: None,
        older_than_days: None,
        free: None,
        free_gb: None,
        cascade: false,
        evict_backed_archive: false,
        allow_unbacked: false,
        include_pinned: false,
        workers: Some(1),
        yes: true,
        dry_run: false,
    };
    cmd_move_dispatch(&cfg_path, &demote_args, true, OutputFormat::Json).unwrap();
    assert!(!p2025_hot.exists());
    assert!(warm_root.join("2025/2025_03_01/IMG_2025.JPG").is_file());

    // 4. Promote back (`move archive --date 2024-06-15 --to hot`) moves IMG_2024 -> ssd_hot preserving Asset ID!
    let promote_args = MoveArgs {
        src_target: Some("archive".into()),
        dst_storage: None,
        to: Some("hot".into()),
        demote: None,
        list_folders: false,
        year: None,
        date: Some("2024-06-15".into()),
        since: None,
        until: None,
        older_than_days: None,
        free: None,
        free_gb: None,
        cascade: false,
        evict_backed_archive: false,
        allow_unbacked: false,
        include_pinned: false,
        workers: Some(1),
        yes: true,
        dry_run: false,
    };
    cmd_move_dispatch(&cfg_path, &promote_args, true, OutputFormat::Json).unwrap();
    assert!(p2024_hot.is_file());
    assert!(!arch_root.join("2024/2024_06_15/IMG_2024.JPG").exists());

    // 5. Moving from backup storage MUST fail closed!
    let bad_backup_move = MoveArgs {
        src_target: Some("nas_bak".into()),
        ..promote_args
    };
    assert!(cmd_move_dispatch(&cfg_path, &bad_backup_move, true, OutputFormat::Json).is_err());

    // 6. `backup --restore --date 2025-03-01 --to hot` auto-picks nas_bak + ssd_hot and copies non-destructively!
    let auto_restore = BackupArgs {
        target: None,
        path_contains: None,
        path_regex: None,
        to: Some("hot".into()),
        restore: Some("auto".into()),
        date: Some("2025-03-01".into()),
        since: None,
        until: None,
        skip_exported: false,
        no_sidecars: false,
        limit: 0,
        cooldown_every: 0,
        cooldown_secs: 0,
        ac_power_only: false,
        yes: true,
        dry_run: false,
    };
    cmd_backup(&cfg_path, &auto_restore, true, OutputFormat::Json).unwrap();
    assert!(p2025_hot.is_file());
    assert!(p2025_nas.is_file());

    let db = Database::open_read_only(&db_path).unwrap();
    let rows = db
        .find(&FindFilter {
            storage_id: Some("ssd_hot".into()),
            path_contains: Some("IMG_2024".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].asset_id, asset_2024);
}

#[test]
fn cascade_move_plans_downstream_first_and_handles_archive_overflow() {
    assert_eq!(parse_size_bytes("1TB").unwrap(), 1_000_000_000_000);
    assert_eq!(parse_size_bytes("500GB").unwrap(), 500_000_000_000);
    assert_eq!(parse_size_bytes("2GiB").unwrap(), 2 * 1_073_741_824);
    assert!(parse_size_bytes("10XB").is_err());

    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("ssd_hot");
    let warm_root = dir.path().join("ssd_warm");
    let arch_root = dir.path().join("hdd_archive");
    let nas_root = dir.path().join("nas_bak");
    std::fs::create_dir_all(hot_root.join("2025/2025_05_01")).unwrap();
    std::fs::create_dir_all(warm_root.join("2024/2024_04_01")).unwrap();
    std::fs::create_dir_all(arch_root.join("2020/2020_01_01")).unwrap();
    std::fs::create_dir_all(arch_root.join("2021/2021_01_01")).unwrap();
    std::fs::create_dir_all(nas_root.join("2025/2025_05_01")).unwrap();
    std::fs::create_dir_all(nas_root.join("2024/2024_04_01")).unwrap();
    std::fs::create_dir_all(nas_root.join("2020/2020_01_01")).unwrap();

    let p_hot = hot_root.join("2025/2025_05_01/HOT.JPG");
    let p_hot_bak = nas_root.join("2025/2025_05_01/HOT.JPG");
    let p_warm = warm_root.join("2024/2024_04_01/WARM.JPG");
    let p_warm_bak = nas_root.join("2024/2024_04_01/WARM.JPG");
    let p_arch_backed = arch_root.join("2020/2020_01_01/OLD_BACKED.JPG");
    let p_arch_backed_nas = nas_root.join("2020/2020_01_01/OLD_BACKED.JPG");
    let p_arch_unbacked = arch_root.join("2021/2021_01_01/UNBACKED.JPG");

    let payload_hot = vec![b'H'; 1000];
    let payload_warm = vec![b'W'; 1000];
    let payload_arch_b = vec![b'A'; 1000];
    let payload_arch_u = vec![b'U'; 1000];
    std::fs::write(&p_hot, &payload_hot).unwrap();
    std::fs::write(&p_hot_bak, &payload_hot).unwrap();
    std::fs::write(&p_warm, &payload_warm).unwrap();
    std::fs::write(&p_warm_bak, &payload_warm).unwrap();
    std::fs::write(&p_arch_backed, &payload_arch_b).unwrap();
    std::fs::write(&p_arch_backed_nas, &payload_arch_b).unwrap();
    std::fs::write(&p_arch_unbacked, &payload_arch_u).unwrap();

    let db_path = dir.path().join("vault.sqlite");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let toml_text = format!(
        r#"[host]
id = "host1"
name = "Host 1"

[general]
db_path = '{}'
log_dir = '{}'

[[storages]]
id = "ssd_hot"
root = '{}'
media = "nvme"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 100

[[storages]]
id = "ssd_warm"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 70

[[storages]]
id = "hdd_archive"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd"
priority = 30

[[storages]]
id = "nas_bak"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas-1"
"#,
        db_path.display(),
        dir.path().join("logs").display(),
        hot_root.display(),
        warm_root.display(),
        arch_root.display(),
        nas_root.display(),
    );
    std::fs::write(&cfg_path, toml_text).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let mut db = Database::open(&db_path).unwrap();
    db.upsert_host("host1", "Host 1", "windows").unwrap();
    for s in &cfg.storages {
        db.upsert_storage(s, "host1", StorageStatus::Online).unwrap();
    }
    let add = |db: &mut Database, st: &str, rel: &str, p: &Path, cap: &str| {
        let h = hash_file(p, HashAlgorithm::Blake3, false).unwrap().hash_hex;
        let meta = std::fs::metadata(p).unwrap();
        let rec = UpsertFileInput {
            storage_id: st.into(),
            rel_path: rel.into(),
            file_name: p.file_name().unwrap().to_string_lossy().into_owned(),
            file_stem: p.file_stem().unwrap().to_string_lossy().into_owned(),
            ext: "jpg".into(),
            byte_size: meta.len(),
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: if st == "nas_bak" { FileRole::Backup } else { FileRole::Original },
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h,
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "fixture".into(),
                captured_at: Some(cap.into()),
                ..Default::default()
            }),
        };
        let r = db.start_scan_run(st, "full").unwrap();
        db.upsert_scanned_batch(&[rec], r).unwrap();
    };
    add(&mut db, "ssd_hot", "2025/2025_05_01/HOT.JPG", &p_hot, "2025-05-01T10:00:00");
    add(&mut db, "nas_bak", "2025/2025_05_01/HOT.JPG", &p_hot_bak, "2025-05-01T10:00:00");
    add(&mut db, "ssd_warm", "2024/2024_04_01/WARM.JPG", &p_warm, "2024-04-01T10:00:00");
    add(&mut db, "nas_bak", "2024/2024_04_01/WARM.JPG", &p_warm_bak, "2024-04-01T10:00:00");
    add(&mut db, "hdd_archive", "2020/2020_01_01/OLD_BACKED.JPG", &p_arch_backed, "2020-01-01T10:00:00");
    add(&mut db, "nas_bak", "2020/2020_01_01/OLD_BACKED.JPG", &p_arch_backed_nas, "2020-01-01T10:00:00");
    add(&mut db, "hdd_archive", "2021/2021_01_01/UNBACKED.JPG", &p_arch_unbacked, "2021-01-01T10:00:00");

    let src_hot = cfg.storages.iter().find(|s| s.id == "ssd_hot").unwrap();

    // Case 1: WARM is full (0 free), ARCHIVE has room (5000 free) -> plans WARM->ARCHIVE FIRST, then HOT->WARM!
    let mut free_map = std::collections::HashMap::new();
    free_map.insert("ssd_hot".into(), 100);
    free_map.insert("ssd_warm".into(), 0);
    free_map.insert("hdd_archive".into(), 5000);
    let plan1 = plan_cascade_move(
        &cfg,
        &db,
        src_hot,
        1000,
        &free_map,
        false,
        false,
        &CascadeSourceFilter::default(),
    )
    .unwrap();
    assert_eq!(plan1.archive_shortfall_bytes, 0);
    assert!(plan1.archive_evictions.is_empty());
    assert_eq!(plan1.steps.len(), 2);
    assert_eq!(plan1.steps[0].stage, "WARM->ARCHIVE");
    assert_eq!(plan1.steps[1].stage, "HOT->WARM");

    // Case 2: Both WARM and ARCHIVE are full (0 free) -> proposes evicting ONLY backed-up 2020/2020_01_01 (NEVER unbacked 2021)!
    free_map.insert("hdd_archive".into(), 0);
    let plan2 = plan_cascade_move(
        &cfg,
        &db,
        src_hot,
        1000,
        &free_map,
        false,
        false,
        &CascadeSourceFilter::default(),
    )
    .unwrap();
    assert_eq!(plan2.archive_shortfall_bytes, 0);
    assert_eq!(plan2.archive_evictions.len(), 1);
    assert_eq!(plan2.archive_evictions[0].folder, "2020/2020_01_01");

    // Case 3: Evict backed-up archive folder safely and verify backup remains intact,
    //         then re-plan with full ARCHIVE -> Fail Closed shortfall (will NOT evict unbacked 2021)!
    drop(db);
    let arch_st = cfg.storages.iter().find(|s| s.id == "hdd_archive").unwrap();
    let ev_res = evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").unwrap();
    assert!(!ev_res.stopped_by_control);
    assert_eq!(ev_res.removed, 1);
    assert_eq!(ev_res.freed_bytes, 1000);
    assert!(!p_arch_backed.exists());
    assert!(p_arch_backed_nas.is_file());
    assert!(p_arch_unbacked.is_file());

    let db = Database::open_read_only(&db_path).unwrap();
    let plan3 = plan_cascade_move(
        &cfg,
        &db,
        src_hot,
        1000,
        &free_map,
        false,
        false,
        &CascadeSourceFilter::default(),
    )
    .unwrap();
    assert!(plan3.archive_evictions.is_empty());
    assert_eq!(plan3.archive_shortfall_bytes, 1000);
}

#[test]
fn issue2_move_protects_externally_edited_source_with_existing_destination_and_post_copy_swap() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("vault.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    let hot_root = tmp.path().join("hot");
    let warm_root = tmp.path().join("warm");
    std::fs::create_dir_all(hot_root.join("2024")).unwrap();
    std::fs::create_dir_all(warm_root.join("2024")).unwrap();

    let p_hot_edited = hot_root.join("2024/a.jpg");
    let p_warm_orig = warm_root.join("2024/a.jpg");
    let p_hot_same = hot_root.join("2024/same.jpg");
    let p_warm_same = warm_root.join("2024/same.jpg");

    std::fs::write(&p_hot_edited, b"original").unwrap();
    std::fs::write(&p_warm_orig, b"original").unwrap();
    std::fs::write(&p_hot_same, b"identical").unwrap();
    std::fs::write(&p_warm_same, b"identical").unwrap();

    let cfg_text = format!(
        r#"[general]
db_path = "{}"

[host]
id = "h1"
name = "TestHost"

[[storages]]
id = "hot_test"
root = "{}"
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "local"

[[storages]]
id = "warm_test"
root = "{}"
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "local"
"#,
        db_path.display().to_string().replace('\\', "\\\\"),
        hot_root.display().to_string().replace('\\', "\\\\"),
        warm_root.display().to_string().replace('\\', "\\\\"),
    );
    std::fs::write(&cfg_path, cfg_text).unwrap();
    cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();
    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    // 1. Externally edit hot_test:2024/a.jpg with the exact same byte size without rescanning
    std::fs::write(&p_hot_edited, b"EDITED!!").unwrap();

    cmd_move(
        &cfg_path,
        MoveOpts {
            from_storage_id: "hot_test",
            to_storage_id: Some("warm_test"),
            list_folders: false,
            path_prefix: Some("2024"),
            year: None,
            from_date: None,
            to_date: None,
            older_than_days: None,
            free_gb: None,
            allow_unbacked: true,
            include_pinned: true,
            workers_override: Some(1),
            yes: true,
            dry_run: false,
            quiet: true,
        },
        OutputFormat::Json,
    )
    .unwrap();

    // Edited source MUST remain intact; existing destination untouched
    assert!(p_hot_edited.is_file(), "externally edited source must NOT be deleted");
    assert_eq!(std::fs::read(&p_hot_edited).unwrap(), b"EDITED!!");
    assert_eq!(std::fs::read(&p_warm_orig).unwrap(), b"original");

    // Identical file MUST be moved cleanly via normal skip
    assert!(!p_hot_same.exists(), "identical source should be removed after verification");
    assert_eq!(std::fs::read(&p_warm_same).unwrap(), b"identical");

    // Failed conflict journal entry must be recorded for a.jpg
    let db = Database::open_read_only(&db_path).unwrap();
    let failed = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("move".into()),
            state: Some("failed".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].src_rel_path.as_deref(), Some("2024/a.jpg"));

    // 2. Direct pre-delete re-verification check detects post-copy source swap
    let swap_src = tmp.path().join("swap_src.jpg");
    let swap_dst = tmp.path().join("swap_dst.jpg");
    std::fs::write(&swap_src, b"copied-v1").unwrap();
    std::fs::write(&swap_dst, b"copied-v1").unwrap();
    let verified_hash = hash_file(&swap_dst, HashAlgorithm::Blake3, false)
        .unwrap()
        .hash_hex;
    assert_eq!(
        verify_source_before_delete(&swap_src, &swap_dst, HashAlgorithm::Blake3, &verified_hash),
        SourcePreDeleteCheck::Match
    );
    // Simulate external replacement after copy/verification and before removal
    std::fs::write(&swap_src, b"swapped!!").unwrap();
    assert!(matches!(
        verify_source_before_delete(&swap_src, &swap_dst, HashAlgorithm::Blake3, &verified_hash),
        SourcePreDeleteCheck::Modified { .. }
    ));
    // Same physical file must also be refused
    assert!(matches!(
        verify_source_before_delete(&swap_dst, &swap_dst, HashAlgorithm::Blake3, &verified_hash),
        SourcePreDeleteCheck::Modified { .. }
    ));

    // 3. Re-review regression: backup with matching edited src+dst vs stale catalog hash MUST NOT
    //    register dst as a healthy backup copy of the old Content.
    let tmp_bk = tempfile::tempdir().unwrap();
    let bk_db = tmp_bk.path().join("vault.db");
    let bk_cfg = tmp_bk.path().join("wing-photovault.toml");
    let bk_hot = tmp_bk.path().join("hot");
    let bk_dst = tmp_bk.path().join("backup");
    std::fs::create_dir_all(bk_hot.join("2024")).unwrap();
    std::fs::create_dir_all(bk_dst.join("2024")).unwrap();
    let p_bk_hot = bk_hot.join("2024/a.jpg");
    let p_bk_dst = bk_dst.join("2024/a.jpg");
    std::fs::write(&p_bk_hot, b"original").unwrap();

    let bk_cfg_text = format!(
        r#"[general]
db_path = '{}'

[host]
id = "h1"
name = "TestHost"

[[storages]]
id = "hot_test"
root = '{}'
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "backup_test"
root = '{}'
media = "hdd"
tier = "backup"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "bak"
"#,
        bk_db.display(),
        bk_hot.display(),
        bk_dst.display(),
    );
    std::fs::write(&bk_cfg, bk_cfg_text).unwrap();
    cmd_init(&bk_cfg, false, OutputFormat::Json).unwrap();
    cmd_scan(
        &bk_cfg,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    // Edit Hot and place the exact same edited bytes at Backup (without rescanning either)
    std::fs::write(&p_bk_hot, b"EDITED!!").unwrap();
    std::fs::write(&p_bk_dst, b"EDITED!!").unwrap();

    cmd_sync_backup(
        &bk_cfg,
        SyncBackupOpts {
            dst_storage_id: "backup_test",
            from_storage_id: Some("hot_test"),
            from_path_prefix: None,
            path_contains: None,
            path_regex: None,
            skip_exported: false,
            include_sidecars: true,
            limit: None,
            cooldown_every: 0,
            cooldown_secs: 0,
            ac_power_only: false,
            dry_run: false,
            quiet: true,
            emit_output: true,
        },
        OutputFormat::Json,
    )
    .unwrap();

    // Backup MUST NOT have been registered as a present copy of the stale Content
    let db_bk = Database::open_read_only(&bk_db).unwrap();
    let bk_rows = db_bk
        .find(&FindFilter {
            storage_id: Some("backup_test".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(
        bk_rows.is_empty(),
        "stale-catalog backup skip must NOT register destination in DB"
    );
    let failed_bk = db_bk
        .list_journal_entries(&JournalFilter {
            op_type: Some("backup".into()),
            state: Some("failed".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert_eq!(failed_bk.len(), 1);
}

#[test]
fn issue4_archive_eviction_verifies_live_healthy_backup_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("vault.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let arch_root = dir.path().join("archive");
    let bak_root = dir.path().join("backup");
    std::fs::create_dir_all(arch_root.join("2020/2020_01_01")).unwrap();
    std::fs::create_dir_all(bak_root.join("2020/2020_01_01")).unwrap();
    // Write .wing-volume-id markers on both storages
    std::fs::write(arch_root.join(".wing-volume-id"), "VOL_ARCH_01\n").unwrap();
    std::fs::write(bak_root.join(".wing-volume-id"), "VOL_BAK_01\n").unwrap();

    let p_arch_1 = arch_root.join("2020/2020_01_01/A.JPG");
    let p_arch_2 = arch_root.join("2020/2020_01_01/B.JPG");
    let p_bak_1 = bak_root.join("2020/2020_01_01/A.JPG");
    let p_bak_2 = bak_root.join("2020/2020_01_01/B.JPG");
    std::fs::write(&p_arch_1, b"archive-file-1-ok").unwrap();
    std::fs::write(&p_arch_2, b"archive-file-2-ok").unwrap();
    std::fs::write(&p_bak_1, b"archive-file-1-ok").unwrap();
    std::fs::write(&p_bak_2, b"archive-file-2-ok").unwrap();

    let cfg_text = format!(
        r#"[general]
db_path = '{}'

[host]
id = "host1"
name = "Host 1"

[[storages]]
id = "hdd_archive"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc-hdd"
volume_id = "VOL_ARCH_01"

[[storages]]
id = "nas_bak"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
failure_domain = "nas-1"
volume_id = "VOL_BAK_01"
"#,
        db_path.display(),
        arch_root.display(),
        bak_root.display(),
    );
    std::fs::write(&cfg_path, cfg_text).unwrap();
    cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();
    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let arch_st = cfg.storages.iter().find(|s| s.id == "hdd_archive").unwrap();

    // 1. Missing backup physical file (catalog stale): refuse AND keep BOTH archive files (pre-check atomicity)
    std::fs::remove_file(&p_bak_2).unwrap();
    assert!(evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").is_err());
    assert!(p_arch_1.is_file(), "A.JPG must NOT be deleted when B.JPG backup is missing");
    assert!(p_arch_2.is_file(), "B.JPG must NOT be deleted when its backup is missing");

    // 2. Same-size corrupted backup (bit rot): refuse AND keep both archive files
    std::fs::write(&p_bak_2, b"CORRUPTED-2-XXXXX").unwrap();
    assert_eq!(std::fs::metadata(&p_bak_2).unwrap().len(), std::fs::metadata(&p_arch_2).unwrap().len());
    assert!(evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").is_err());
    assert!(p_arch_1.is_file());
    assert!(p_arch_2.is_file());
    // Restore healthy backup B.JPG
    std::fs::write(&p_bak_2, b"archive-file-2-ok").unwrap();

    // 3. Backup volume identity mismatch: refuse AND keep both archive files
    std::fs::write(bak_root.join(".wing-volume-id"), "WRONG_VOL_99\n").unwrap();
    assert!(evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").is_err());
    assert!(p_arch_1.is_file());
    assert!(p_arch_2.is_file());
    std::fs::write(bak_root.join(".wing-volume-id"), "VOL_BAK_01\n").unwrap();

    // 4. Offline backup storage: refuse AND keep both archive files
    let mut offline_cfg = cfg.clone();
    offline_cfg
        .storages
        .iter_mut()
        .find(|s| s.id == "nas_bak")
        .unwrap()
        .root = dir.path().join("nonexistent_offline_backup");
    assert!(evict_backed_archive_folder(&offline_cfg, arch_st, "2020/2020_01_01").is_err());
    assert!(p_arch_1.is_file());
    assert!(p_arch_2.is_file());

    // 5. Externally modified archive file (same size): refuse AND keep both archive files
    std::fs::write(&p_arch_1, b"EDITED-ARCH-1-XXX").unwrap();
    assert!(evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").is_err());
    assert_eq!(std::fs::read(&p_arch_1).unwrap(), b"EDITED-ARCH-1-XXX");
    assert!(p_arch_2.is_file());
    // Restore original archive A.JPG
    std::fs::write(&p_arch_1, b"archive-file-1-ok").unwrap();

    // 5b. Safety lock contention (archive Shared, catalog Exclusive, backup Exclusive):
    //     eviction must fail closed and leave BOTH archive files and catalog rows untouched.
    {
        let lock_dir =
            wing_photovault_core::safety_lock::SafetyLockDir::for_catalog_db(&cfg.general.db_path)
                .unwrap();
        let db_before = Database::open_read_only(&cfg.general.db_path).unwrap();
        let count_before = db_before.scan_file_count("hdd_archive").unwrap();
        drop(db_before);

        for (label, req) in [
            (
                "archive shared lock",
                wing_photovault_core::safety_lock::LockRequest::new()
                    .with_storage("hdd_archive", wing_photovault_core::safety_lock::LockMode::Shared),
            ),
            (
                "catalog exclusive lock",
                wing_photovault_core::safety_lock::LockRequest::new()
                    .with_catalog(wing_photovault_core::safety_lock::LockMode::Exclusive),
            ),
            (
                "backup exclusive lock",
                wing_photovault_core::safety_lock::LockRequest::new()
                    .with_storage("nas_bak", wing_photovault_core::safety_lock::LockMode::Exclusive),
            ),
        ] {
            let _guard = lock_dir.try_acquire(&req).unwrap();
            assert!(
                evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").is_err(),
                "eviction must fail closed under {label}"
            );
            assert!(p_arch_1.is_file(), "A.JPG must remain under {label}");
            assert!(p_arch_2.is_file(), "B.JPG must remain under {label}");
            let db_after = Database::open_read_only(&cfg.general.db_path).unwrap();
            assert_eq!(
                db_after.scan_file_count("hdd_archive").unwrap(),
                count_before,
                "catalog row count must remain unchanged under {label}"
            );
        }
    }

    // 6. Healthy live backup + matching volume_id + unmodified archive: eviction succeeds cleanly
    let ev_res = evict_backed_archive_folder(&cfg, arch_st, "2020/2020_01_01").unwrap();
    assert!(!ev_res.stopped_by_control);
    assert_eq!(ev_res.removed, 2);
    assert_eq!(ev_res.freed_bytes, 34);
    assert!(!p_arch_1.exists());
    assert!(!p_arch_2.exists());
    assert!(p_bak_1.is_file());
    assert!(p_bak_2.is_file());

    // 7. Re-review regression: different storage IDs pointing to the SAME physical root (or alias path)
    //    MUST NOT count self-copy as a healthy backup and MUST keep the archive file.
    let dir_same = tempfile::tempdir().unwrap();
    let db_same = dir_same.path().join("vault.db");
    let cfg_same = dir_same.path().join("wing-photovault.toml");
    let shared_root = dir_same.path().join("shared");
    std::fs::create_dir_all(shared_root.join("2024")).unwrap();
    let p_only = shared_root.join("2024/old.jpg");
    std::fs::write(&p_only, b"last-physical-copy").unwrap();

    // Alias path to the exact same directory (`shared/../shared`)
    let alias_root = shared_root.join("..").join("shared");
    let cfg_same_text = format!(
        r#"[general]
db_path = '{}'

[host]
id = "host1"
name = "Host 1"

[[storages]]
id = "arch_shared"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "bak_same_root"
root = '{}'
media = "hdd"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
failure_domain = "pc"

[[storages]]
id = "bak_alias_root"
root = '{}'
media = "hdd"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
failure_domain = "pc"
"#,
        db_same.display(),
        shared_root.display(),
        shared_root.display(),
        alias_root.display(),
    );
    std::fs::write(&cfg_same, cfg_same_text).unwrap();
    cmd_init(&cfg_same, false, OutputFormat::Json).unwrap();
    cmd_scan(
        &cfg_same,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();
    let loaded_same = Config::load(&cfg_same).unwrap();
    let arch_shared_st = loaded_same
        .storages
        .iter()
        .find(|s| s.id == "arch_shared")
        .unwrap();
    assert!(
        evict_backed_archive_folder(&loaded_same, arch_shared_st, "2024").is_err(),
        "self-copy via same root or alias path must NOT authorize archive eviction"
    );
    assert!(
        p_only.is_file(),
        "only physical copy must remain intact when backup points to same file"
    );
}

#[test]
fn issue3_cascade_authorization_matrix_and_e2e_fail_closed() {
    // 1. Matrix test: output format (3) x tty (2) x yes (2) x evict_backed_archive (2) x has_evictions (2)
    for fmt in [OutputFormat::Text, OutputFormat::Json, OutputFormat::Jsonl] {
        for is_tty in [false, true] {
            for yes in [false, true] {
                for evict_flag in [false, true] {
                    // Case A: archive evictions required
                    let res_ev = evaluate_cascade_authorization(
                        true,
                        1,
                        yes,
                        evict_flag,
                        is_tty,
                        fmt,
                    );
                    if !evict_flag {
                        assert!(
                            res_ev.is_err(),
                            "must refuse eviction without --evict-backed-archive (fmt={fmt:?}, tty={is_tty}, yes={yes})"
                        );
                    } else if yes {
                        assert_eq!(res_ev.unwrap(), CascadeAuthDecision::Authorized);
                    } else if is_tty && matches!(fmt, OutputFormat::Text) {
                        assert_eq!(
                            res_ev.unwrap(),
                            CascadeAuthDecision::NeedInteractiveConfirm { has_evictions: true }
                        );
                    } else {
                        assert!(
                            res_ev.is_err(),
                            "must refuse non-interactive/structured without --yes (fmt={fmt:?}, tty={is_tty})"
                        );
                    }

                    // Case B: no archive evictions (cascade move only)
                    let res_mv = evaluate_cascade_authorization(
                        false,
                        0,
                        yes,
                        evict_flag,
                        is_tty,
                        fmt,
                    );
                    if yes {
                        assert_eq!(res_mv.unwrap(), CascadeAuthDecision::Authorized);
                    } else if is_tty && matches!(fmt, OutputFormat::Text) {
                        assert_eq!(
                            res_mv.unwrap(),
                            CascadeAuthDecision::NeedInteractiveConfirm { has_evictions: false }
                        );
                    } else {
                        assert!(
                            res_mv.is_err(),
                            "must refuse cascade move without --yes in non-interactive/json/jsonl (fmt={fmt:?}, tty={is_tty})"
                        );
                    }
                }
            }
        }
    }

    // 2. E2E test: JSON/JSONL without --yes or without --evict-backed-archive MUST leave files & DB untouched
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("vault.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let hot_root = dir.path().join("hot");
    let arch_root = dir.path().join("archive");
    let bak_root = dir.path().join("backup");
    std::fs::create_dir_all(hot_root.join("2025/2025_05_01")).unwrap();
    std::fs::create_dir_all(arch_root.join("2020/2020_01_01")).unwrap();
    std::fs::create_dir_all(bak_root.join("2020/2020_01_01")).unwrap();

    let p_hot = hot_root.join("2025/2025_05_01/NEW.JPG");
    let p_arch = arch_root.join("2020/2020_01_01/OLD.JPG");
    let p_bak = bak_root.join("2020/2020_01_01/OLD.JPG");
    std::fs::write(&p_hot, b"12345678").unwrap();
    std::fs::write(&p_arch, b"old-copy").unwrap();
    std::fs::write(&p_bak, b"old-copy").unwrap();

    // Force ARCHIVE usable free space = 0 by setting min_free_gb larger than any real drive
    let cfg_text = format!(
        r#"[general]
db_path = '{}'

[host]
id = "host1"
name = "Host 1"

[[storages]]
id = "hot_test"
root = '{}'
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "arch_test"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
min_free_gb = 9999999

[[storages]]
id = "bak_test"
root = '{}'
media = "nas"
tier = "backup"
access_mode = "read_only"
backup_mode = "external"
failure_domain = "nas"
"#,
        db_path.display(),
        hot_root.display(),
        arch_root.display(),
        bak_root.display(),
    );
    std::fs::write(&cfg_path, cfg_text).unwrap();
    cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();
    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();
    let cfg = Config::load(&cfg_path).unwrap();

    let base_args = |yes: bool, evict: bool| MoveArgs {
        src_target: Some("hot_test".into()),
        dst_storage: None,
        to: None,
        demote: None,
        list_folders: false,
        year: None,
        date: None,
        since: None,
        until: None,
        older_than_days: None,
        free: Some("1B".into()),
        free_gb: None,
        cascade: false,
        evict_backed_archive: evict,
        allow_unbacked: true,
        include_pinned: false,
        workers: Some(1),
        yes,
        dry_run: false,
    };

    // JSON without --yes and without --evict-backed-archive -> MUST fail and keep all files
    for fmt in [OutputFormat::Json, OutputFormat::Jsonl, OutputFormat::Text] {
        assert!(cmd_move_cascade(&cfg_path, &cfg, &base_args(false, false), 1, true, fmt).is_err());
        assert!(cmd_move_cascade(&cfg_path, &cfg, &base_args(true, false), 1, true, fmt).is_err());
        assert!(cmd_move_cascade(&cfg_path, &cfg, &base_args(false, true), 1, true, fmt).is_err());
    }
    assert!(p_hot.is_file(), "hot file must remain untouched on refused cascade");
    assert!(p_arch.is_file(), "archive file must remain untouched on refused cascade");
    assert!(p_bak.is_file());
    let db = Database::open_read_only(&db_path).unwrap();
    assert_eq!(
        db.list_journal_entries(&JournalFilter {
            op_type: None,
            state: None,
            incomplete_only: false,
            limit: None,
        })
        .unwrap()
        .len(),
        0,
        "no journal mutations should be written when authorization fails"
    );
}

#[test]
fn issue5_demote_omitted_source_moves_each_file_exactly_once_and_matches_dry_run() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("vault.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let hot1 = dir.path().join("hot1");
    let hot2 = dir.path().join("hot2");
    let warm1 = dir.path().join("warm1");
    let warm2 = dir.path().join("warm2");
    let arch1 = dir.path().join("arch1");
    for d in [&hot1, &hot2, &warm1, &warm2, &arch1] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(hot1.join("2024/2024_01_01")).unwrap();
    std::fs::create_dir_all(hot2.join("2024/2024_01_02")).unwrap();
    std::fs::create_dir_all(warm1.join("2024/2024_01_03")).unwrap();

    let p_hot1 = hot1.join("2024/2024_01_01/H1.JPG");
    let p_hot2 = hot2.join("2024/2024_01_02/H2.JPG");
    let p_warm1 = warm1.join("2024/2024_01_03/W1.JPG");
    std::fs::write(&p_hot1, b"hot1-file").unwrap();
    std::fs::write(&p_hot2, b"hot2-file").unwrap();
    std::fs::write(&p_warm1, b"warm1-file").unwrap();

    let cfg_text = format!(
        r#"[general]
db_path = '{}'

[host]
id = "host1"
name = "Host 1"

[[storages]]
id = "hot_1"
root = '{}'
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 100

[[storages]]
id = "hot_2"
root = '{}'
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 90

[[storages]]
id = "warm_1"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 80

[[storages]]
id = "warm_2"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 70

[[storages]]
id = "arch_1"
root = '{}'
media = "hdd"
tier = "archive"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
priority = 30
"#,
        db_path.display(),
        hot1.display(),
        hot2.display(),
        warm1.display(),
        warm2.display(),
        arch1.display(),
    );
    std::fs::write(&cfg_path, cfg_text).unwrap();
    cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();

    let cfg = Config::load(&cfg_path).unwrap();
    let mut db = Database::open(&db_path).unwrap();
    let add = |db: &mut Database, st: &str, rel: &str, p: &Path, cap: &str| {
        let h = hash_file(p, HashAlgorithm::Blake3, false).unwrap().hash_hex;
        let meta = std::fs::metadata(p).unwrap();
        let rec = UpsertFileInput {
            storage_id: st.into(),
            rel_path: rel.into(),
            file_name: p.file_name().unwrap().to_string_lossy().into_owned(),
            file_stem: p.file_stem().unwrap().to_string_lossy().into_owned(),
            ext: "jpg".into(),
            byte_size: meta.len(),
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h,
            partial_hash: None,
            metadata: Some(ExtractedMetadata {
                extractor: "fixture".into(),
                captured_at: Some(cap.into()),
                ..Default::default()
            }),
        };
        let r = db.start_scan_run(st, "full").unwrap();
        db.upsert_scanned_batch(&[rec], r).unwrap();
    };
    add(&mut db, "hot_1", "2024/2024_01_01/H1.JPG", &p_hot1, "2024-01-01T12:00:00");
    add(&mut db, "hot_2", "2024/2024_01_02/H2.JPG", &p_hot2, "2024-01-02T12:00:00");
    add(&mut db, "warm_1", "2024/2024_01_03/W1.JPG", &p_warm1, "2024-01-03T12:00:00");
    drop(db);
    let _ = cfg;

    let mk_args = |dry_run: bool, yes: bool| MoveArgs {
        src_target: None,
        dst_storage: None,
        to: None,
        demote: Some(1),
        list_folders: false,
        year: Some("2024".into()),
        date: None,
        since: None,
        until: None,
        older_than_days: None,
        free: None,
        free_gb: None,
        cascade: false,
        evict_backed_archive: false,
        allow_unbacked: true,
        include_pinned: false,
        workers: Some(1),
        yes,
        dry_run,
    };

    // Dry-run leaves everything untouched
    cmd_move_dispatch(&cfg_path, &mk_args(true, false), true, OutputFormat::Json).unwrap();
    assert!(p_hot1.is_file());
    assert!(p_hot2.is_file());
    assert!(p_warm1.is_file());

    // Actual execution: H1 & H2 MUST land in WARM (NOT Archive!), W1 MUST land in ARCHIVE
    cmd_move_dispatch(&cfg_path, &mk_args(false, true), true, OutputFormat::Json).unwrap();

    assert!(!p_hot1.exists());
    assert!(!p_hot2.exists());
    assert!(!p_warm1.exists());

    // H1 and H2 must be on warm_1 (highest priority warm), NOT on arch_1
    assert!(warm1.join("2024/2024_01_01/H1.JPG").is_file(), "H1 must demote 1 step to warm");
    assert!(warm1.join("2024/2024_01_02/H2.JPG").is_file(), "H2 must demote 1 step to warm");
    assert!(!arch1.join("2024/2024_01_01/H1.JPG").exists(), "H1 must NOT double-demote to archive");
    assert!(!arch1.join("2024/2024_01_02/H2.JPG").exists(), "H2 must NOT double-demote to archive");

    // W1 must be on arch_1
    assert!(arch1.join("2024/2024_01_03/W1.JPG").is_file(), "W1 must demote 1 step to archive");

    // Each file_id was moved exactly once (total 3 committed move journal rows)
    let db = Database::open_read_only(&db_path).unwrap();
    let committed = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("move".into()),
            state: Some("committed".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert_eq!(committed.len(), 3, "each of the 3 files must be moved exactly once");
}

#[test]
fn issue6_cascade_respects_year_date_range_and_older_than_days_filters() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("vault.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let hot_root = dir.path().join("hot");
    let warm_root = dir.path().join("warm");
    std::fs::create_dir_all(hot_root.join("2020/2020_01_01")).unwrap();
    std::fs::create_dir_all(hot_root.join("2024/2024_06_15")).unwrap();
    std::fs::create_dir_all(hot_root.join("undated")).unwrap();
    std::fs::create_dir_all(&warm_root).unwrap();

    let p_2020 = hot_root.join("2020/2020_01_01/OLD.JPG");
    let p_2024 = hot_root.join("2024/2024_06_15/MID.JPG");
    let p_undated = hot_root.join("undated/NO_EXIF.JPG");
    std::fs::write(&p_2020, b"old-2020").unwrap();
    std::fs::write(&p_2024, b"mid-2024").unwrap();
    std::fs::write(&p_undated, b"no-exif!").unwrap();

    let cfg_text = format!(
        r#"[general]
db_path = '{}'

[host]
id = "host1"
name = "Host 1"

[[storages]]
id = "hot_test"
root = '{}'
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "warm_test"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
"#,
        db_path.display(),
        hot_root.display(),
        warm_root.display(),
    );
    std::fs::write(&cfg_path, cfg_text).unwrap();
    cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();
    let cfg = Config::load(&cfg_path).unwrap();

    let mut db = Database::open(&db_path).unwrap();
    let add = |db: &mut Database, rel: &str, p: &Path, cap: Option<&str>| {
        let h = hash_file(p, HashAlgorithm::Blake3, false).unwrap().hash_hex;
        let rec = UpsertFileInput {
            storage_id: "hot_test".into(),
            rel_path: rel.into(),
            file_name: p.file_name().unwrap().to_string_lossy().into_owned(),
            file_stem: p.file_stem().unwrap().to_string_lossy().into_owned(),
            ext: "jpg".into(),
            byte_size: 8,
            mtime_ns: 1_700_000_000_000_000_000,
            ctime_ns: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h,
            partial_hash: None,
            metadata: cap.map(|ts| ExtractedMetadata {
                extractor: "fixture".into(),
                captured_at: Some(ts.into()),
                ..Default::default()
            }),
        };
        let r = db.start_scan_run("hot_test", "full").unwrap();
        db.upsert_scanned_batch(&[rec], r).unwrap();
    };
    add(&mut db, "2020/2020_01_01/OLD.JPG", &p_2020, Some("2020-01-01T10:00:00"));
    add(&mut db, "2024/2024_06_15/MID.JPG", &p_2024, Some("2024-06-15T10:00:00"));
    add(&mut db, "undated/NO_EXIF.JPG", &p_undated, None);

    let src_hot = cfg.storages.iter().find(|s| s.id == "hot_test").unwrap();
    let mut free_map = std::collections::HashMap::new();
    free_map.insert("hot_test".into(), 100);
    free_map.insert("warm_test".into(), 10_000);

    // 1. Non-matching year (1900): must yield 0 planned bytes (undated file MUST NOT leak in)
    let p_1900 = plan_cascade_move(
        &cfg,
        &db,
        src_hot,
        1,
        &free_map,
        true,
        false,
        &CascadeSourceFilter {
            year: Some("1900".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(p_1900.planned_free_bytes, 0);
    assert!(p_1900.steps.is_empty());

    // 2. Date range (--since / --until) selects ONLY 2024/2024_06_15
    let p_range = plan_cascade_move(
        &cfg,
        &db,
        src_hot,
        100,
        &free_map,
        true,
        false,
        &CascadeSourceFilter {
            from_date: Some("2024-01-01".into()),
            to_date: Some("2024-12-31T23:59:59".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(p_range.steps.len(), 1);
    assert_eq!(p_range.steps[0].folder, "2024/2024_06_15");

    // 3. --older-than-days 1500 excludes 2024 and undated, selects ONLY 2020
    let p_older = plan_cascade_move(
        &cfg,
        &db,
        src_hot,
        100,
        &free_map,
        true,
        false,
        &CascadeSourceFilter {
            older_than_days: Some(1500),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(p_older.steps.len(), 1);
    assert_eq!(p_older.steps[0].folder, "2020/2020_01_01");
    drop(db);

    // 4. Both auto-cascade (`--free` only) and explicit `--cascade` respect `--year 1900` (no files moved)
    for explicit_cascade in [false, true] {
        let args = MoveArgs {
            src_target: Some("hot_test".into()),
            dst_storage: None,
            to: None,
            demote: None,
            list_folders: false,
            year: Some("1900".into()),
            date: None,
            since: None,
            until: None,
            older_than_days: None,
            free: Some("1B".into()),
            free_gb: None,
            cascade: explicit_cascade,
            evict_backed_archive: false,
            allow_unbacked: true,
            include_pinned: false,
            workers: Some(1),
            yes: true,
            dry_run: false,
        };
        cmd_move_dispatch(&cfg_path, &args, true, OutputFormat::Json).unwrap();
        assert!(p_2020.is_file());
        assert!(p_2024.is_file());
        assert!(p_undated.is_file());
    }

    // 5. Auto-cascade with `--date 2024-06-15` moves ONLY 2024/2024_06_15
    let args_date = MoveArgs {
        src_target: Some("hot_test".into()),
        dst_storage: None,
        to: None,
        demote: None,
        list_folders: false,
        year: None,
        date: Some("2024-06-15".into()),
        since: None,
        until: None,
        older_than_days: None,
        free: Some("1B".into()),
        free_gb: None,
        cascade: false,
        evict_backed_archive: false,
        allow_unbacked: true,
        include_pinned: false,
        workers: Some(1),
        yes: true,
        dry_run: false,
    };
    cmd_move_dispatch(&cfg_path, &args_date, true, OutputFormat::Json).unwrap();
    assert!(p_2020.is_file(), "2020 must NOT be moved when --date 2024-06-15 is given");
    assert!(!p_2024.exists(), "2024 should be moved by --date 2024-06-15");
    assert!(warm_root.join("2024/2024_06_15/MID.JPG").is_file());
    assert!(p_undated.is_file(), "undated file must NOT be moved");

    // 6. Re-review regression: single-file path filter & deep subfolder path filter in cascade
    //    MUST NOT widen to sibling files in the same event folder (both auto-cascade & explicit --cascade).
    for (idx, explicit_cascade) in [false, true].into_iter().enumerate() {
        let sub_dir = tempfile::tempdir().unwrap();
        let sub_db = sub_dir.path().join("vault.db");
        let sub_cfg = sub_dir.path().join("wing-photovault.toml");
        let sub_hot = sub_dir.path().join("hot");
        let sub_warm = sub_dir.path().join("warm");
        std::fs::create_dir_all(sub_hot.join("2024/2024_01_01/sub")).unwrap();
        std::fs::create_dir_all(&sub_warm).unwrap();

        let p_a = sub_hot.join("2024/2024_01_01/a.jpg");
        let p_b = sub_hot.join("2024/2024_01_01/b.jpg");
        let p_sub = sub_hot.join("2024/2024_01_01/sub/c.jpg");
        std::fs::write(&p_a, format!("file-a-{idx}")).unwrap();
        std::fs::write(&p_b, format!("file-b-{idx}")).unwrap();
        std::fs::write(&p_sub, format!("file-c-{idx}")).unwrap();

        let sub_cfg_text = format!(
            r#"[general]
db_path = '{}'

[host]
id = "host1"
name = "Host 1"

[[storages]]
id = "hot_test"
root = '{}'
media = "ssd"
tier = "hot"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"

[[storages]]
id = "warm_test"
root = '{}'
media = "ssd"
tier = "warm"
access_mode = "managed"
backup_mode = "none"
failure_domain = "pc"
"#,
            sub_db.display(),
            sub_hot.display(),
            sub_warm.display(),
        );
        std::fs::write(&sub_cfg, sub_cfg_text).unwrap();
        cmd_init(&sub_cfg, false, OutputFormat::Json).unwrap();
        cmd_scan(
            &sub_cfg,
            ScanOpts {
                storage_filter: None,
                full: true,
                export_jsonl: false,
                cooldown_every: 0,
                cooldown_secs: 0,
                max_files: None,
                max_duration: None,
                ac_power_only: false,
                quiet: true,
                format: OutputFormat::Json,
            },
        )
        .unwrap();

        // 6a. Single-file target: ONLY a.jpg must move; b.jpg and sub/c.jpg must stay on Hot
        let args_single = MoveArgs {
            src_target: Some("hot_test:/2024/2024_01_01/a.jpg".into()),
            dst_storage: None,
            to: None,
            demote: None,
            list_folders: false,
            year: None,
            date: None,
            since: None,
            until: None,
            older_than_days: None,
            free: Some("1B".into()),
            free_gb: None,
            cascade: explicit_cascade,
            evict_backed_archive: false,
            allow_unbacked: true,
            include_pinned: false,
            workers: Some(1),
            yes: true,
            dry_run: false,
        };
        cmd_move_dispatch(&sub_cfg, &args_single, true, OutputFormat::Json).unwrap();
        assert!(!p_a.exists(), "a.jpg must be moved");
        assert!(sub_warm.join("2024/2024_01_01/a.jpg").is_file());
        assert!(p_b.is_file(), "sibling b.jpg must NOT be moved when targeting a.jpg");
        assert!(p_sub.is_file(), "sub/c.jpg must NOT be moved when targeting a.jpg");

        // 6b. Deep subfolder target (`2024/2024_01_01/sub`): ONLY sub/c.jpg must move; b.jpg must stay on Hot
        let args_sub = MoveArgs {
            src_target: Some("hot_test:/2024/2024_01_01/sub".into()),
            ..args_single
        };
        cmd_move_dispatch(&sub_cfg, &args_sub, true, OutputFormat::Json).unwrap();
        assert!(!p_sub.exists(), "sub/c.jpg must be moved");
        assert!(sub_warm.join("2024/2024_01_01/sub/c.jpg").is_file());
        assert!(p_b.is_file(), "b.jpg outside sub/ must NOT be moved");

        // Verify committed journal has exactly 2 moved files (a.jpg + sub/c.jpg)
        let db_check = Database::open_read_only(&sub_db).unwrap();
        let moved_j = db_check
            .list_journal_entries(&JournalFilter {
                op_type: Some("move".into()),
                state: Some("committed".into()),
                incomplete_only: false,
                limit: None,
            })
            .unwrap();
        assert_eq!(moved_j.len(), 2);
    }
}

#[test]
fn issue7_manifest_reference_syntax_and_options_work() {
    // 1. CLI parsing: canonical reference positional syntax `manifest export <STORAGE_ID> <OUT_JSONL>`
    let p1 = Cli::try_parse_from(["wingpv", "manifest", "export", "nas_bak", "out.jsonl"]).unwrap();
    match p1.command {
        Commands::Manifest(args) => match args.subcommand {
            ManifestSubcommand::Export {
                storage_pos,
                output_pos,
                storage,
                output,
            } => {
                assert_eq!(storage_pos.as_deref(), Some("nas_bak"));
                assert_eq!(output_pos.as_deref(), Some(Path::new("out.jsonl")));
                assert!(storage.is_none());
                assert!(output.is_none());
            }
            other => panic!("expected Manifest Export, got {other:?}"),
        },
        other => panic!("expected Manifest, got {other:?}"),
    }

    // 2. CLI parsing: backwards-compatible flag syntax `manifest export --storage <ID> -o <FILE>`
    let p2 = Cli::try_parse_from([
        "wingpv", "manifest", "export", "--storage", "nas_bak", "-o", "out.jsonl",
    ])
    .unwrap();
    match p2.command {
        Commands::Manifest(args) => match args.subcommand {
            ManifestSubcommand::Export {
                storage_pos,
                output_pos,
                storage,
                output,
            } => {
                assert!(storage_pos.is_none());
                assert!(output_pos.is_none());
                assert_eq!(storage.as_deref(), Some("nas_bak"));
                assert_eq!(output.as_deref(), Some(Path::new("out.jsonl")));
            }
            other => panic!("expected Manifest Export, got {other:?}"),
        },
        other => panic!("expected Manifest, got {other:?}"),
    }

    // 3. Conflicting positional + flag storage must be rejected
    assert!(Cli::try_parse_from([
        "wingpv", "manifest", "export", "nas_bak", "--storage", "other"
    ])
    .is_err());

    // 4. CLI parsing: canonical reference `manifest emit` with `--hash sha256` and repeatable `--exclude`
    let p3 = Cli::try_parse_from([
        "wingpv",
        "manifest",
        "emit",
        "/photos",
        "--storage",
        "nas_bak",
        "--hash",
        "sha256",
        "--exclude",
        "Export",
        "--exclude",
        "Temp",
        "-o",
        "nas.jsonl",
    ])
    .unwrap();
    match p3.command {
        Commands::Manifest(args) => match args.subcommand {
            ManifestSubcommand::Emit {
                source,
                storage,
                output,
                hash,
                exclude,
                ..
            } => {
                assert_eq!(source, PathBuf::from("/photos"));
                assert_eq!(storage, "nas_bak");
                assert_eq!(output.as_deref(), Some(Path::new("nas.jsonl")));
                assert_eq!(hash.as_deref(), Some("sha256"));
                assert_eq!(exclude, vec!["Export".to_string(), "Temp".to_string()]);
            }
            other => panic!("expected Manifest Emit, got {other:?}"),
        },
        other => panic!("expected Manifest, got {other:?}"),
    }

    // 5. E2E execution: `cmd_emit_manifest` honors `--hash sha256` and `--exclude Export`
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    let src_dir = tmp.path().join("photos");
    let out_jsonl = tmp.path().join("emitted.jsonl");
    std::fs::create_dir_all(src_dir.join("2024")).unwrap();
    std::fs::create_dir_all(src_dir.join("Export")).unwrap();
    std::fs::write(src_dir.join("2024/keep.jpg"), b"keep-photo-bytes").unwrap();
    std::fs::write(src_dir.join("Export/skip.jpg"), b"skip-export-bytes").unwrap();

    cmd_emit_manifest(
        &cfg_path,
        &src_dir,
        "nas_test",
        Some(&out_jsonl),
        Some("sha256"),
        false,
        0,
        0,
        None,
        None,
        None,
        vec!["Export".into()],
        false,
        OutputFormat::Json,
    )
    .unwrap();

    let lines: Vec<String> = std::fs::read_to_string(&out_jsonl)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(lines.len(), 1, "Export/skip.jpg must be excluded");
    let rec: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(rec["rel_path"], "2024/keep.jpg");
    assert_eq!(rec["hash_algo"], "sha256");

    // Unsupported --hash algorithm fails closed
    assert!(cmd_emit_manifest(
        &cfg_path,
        &src_dir,
        "nas_test",
        Some(&out_jsonl),
        Some("md5"),
        false,
        0,
        0,
        None,
        None,
        None,
        vec![],
        false,
        OutputFormat::Json,
    )
    .is_err());
}

#[test]
fn quarantine_dry_run_skips_full_hash_but_real_run_enforces_hash_fail_closed() {
    let dir = tempdir().unwrap();
    let arch_root = dir.path().join("hdd_archive");
    std::fs::create_dir_all(arch_root.join("2024")).unwrap();
    std::fs::create_dir_all(arch_root.join("misc")).unwrap();

    let payload = b"0123456789abcdef-duplicate-photo-bytes";
    let keep_path = arch_root.join("2024/IMG_0001.JPG");
    let dup_path = arch_root.join("misc/IMG_0001_copy.JPG");

    let db_path = dir.path().join("vault.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = dir.path().join("wing-photovault.toml");
    let cfg_toml = format!(
        r#"
[general]
db_path = "{}"

[host]
id = "test-host"
name = "Test Host"

[[storages]]
id = "hdd_archive"
label = "Archive HDD"
root = "{}"
tier = "archive"
media = "hdd"
access_mode = "managed"
priority = 50
"#,
        db_path.to_string_lossy().replace('\\', "\\\\"),
        arch_root.to_string_lossy().replace('\\', "\\\\"),
    );
    std::fs::write(&cfg_path, cfg_toml).unwrap();

    // Catalog keep_path before dup_path via two scans so keeper selection by earliest
    // file_id is deterministic across filesystems whose directory iteration order is not
    // alphabetical (e.g., UFS/ZFS/ext4 on FreeBSD/Linux).
    std::fs::write(&keep_path, payload).unwrap();
    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    std::fs::write(&dup_path, payload).unwrap();
    cmd_scan(
        &cfg_path,
        ScanOpts {
            storage_filter: None,
            full: true,
            export_jsonl: false,
            cooldown_every: 0,
            cooldown_secs: 0,
            max_files: None,
            max_duration: None,
            ac_power_only: false,
            quiet: true,
            format: OutputFormat::Json,
        },
    )
    .unwrap();

    // 1. Dry-run with normal files succeeds without mutating disk or DB
    cmd_quarantine(
        &cfg_path,
        QuarantineOpts {
            list_only: false,
            duplicates: true,
            to_dir: None,
            storage_id: Some("hdd_archive".into()),
            path_prefix: Some("misc".into()),
            path_contains: None,
            path_regex: None,
            min_bytes: 0,
            limit: Some(50),
            dry_run: true,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(dup_path.is_file());
    assert!(keep_path.is_file());

    // 2. Tamper dup with same byte size but different bytes:
    //    real run MUST still detect hash mismatch via full hash_file (Fail Closed) and refuse quarantine!
    let tampered_same_len = b"XXXXXXXXXXXXXXXX-tampered--photo-bytes";
    assert_eq!(tampered_same_len.len(), payload.len());
    std::fs::write(&dup_path, tampered_same_len).unwrap();

    cmd_quarantine(
        &cfg_path,
        QuarantineOpts {
            list_only: false,
            duplicates: true,
            to_dir: None,
            storage_id: Some("hdd_archive".into()),
            path_prefix: Some("misc".into()),
            path_contains: None,
            path_regex: None,
            min_bytes: 0,
            limit: Some(50),
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    // Tampered file must NOT be moved or recorded in quarantine_records
    assert!(dup_path.is_file());
    assert_eq!(std::fs::read(&dup_path).unwrap(), tampered_same_len);
    {
        let db = Database::open_read_only(&db_path).unwrap();
        assert!(db.list_quarantine_records(true, None).unwrap().is_empty());
    }

    // 3. Restore original bytes and run real quarantine -> should move dup to hidden quarantine dir
    std::fs::write(&dup_path, payload).unwrap();
    cmd_quarantine(
        &cfg_path,
        QuarantineOpts {
            list_only: false,
            duplicates: true,
            to_dir: None,
            storage_id: Some("hdd_archive".into()),
            path_prefix: Some("misc".into()),
            path_contains: None,
            path_regex: None,
            min_bytes: 0,
            limit: Some(50),
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(!dup_path.exists());
    assert!(keep_path.is_file());
    {
        let db = Database::open_read_only(&db_path).unwrap();
        assert_eq!(db.list_quarantine_records(true, None).unwrap().len(), 1);
    }
}

#[test]
fn trash_to_quarantine_roundtrip_works_for_direct_and_quarantine_origin() {
    use wing_photovault_core::hashing::hash_file;
    use wing_photovault_core::model::{HashAlgorithm, MediaKind};
    use wing_photovault_db::UpsertFileInput;

    let tmp = tempfile::tempdir().unwrap();
    let hot_root = tmp.path().join("hot");
    std::fs::create_dir_all(&hot_root).unwrap();
    let db_path = tmp.path().join("catalog.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[general]
db_path = "{}"

[host]
id = "test-host"
name = "Test Host"

[[storages]]
id = "ssd_hot"
name = "Hot SSD"
root = "{}"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"
"#,
            db_path.to_string_lossy().replace('\\', "\\\\"),
            hot_root.to_string_lossy().replace('\\', "\\\\"),
        ),
    )
    .unwrap();

    let p_direct = hot_root.join("direct.jpg");
    let p_keep = hot_root.join("keep.jpg");
    let p_dup = hot_root.join("dup.jpg");
    std::fs::write(&p_direct, b"direct-trash-bytes").unwrap();
    std::fs::write(&p_keep, b"shared-dup-bytes").unwrap();
    std::fs::write(&p_dup, b"shared-dup-bytes").unwrap();

    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host(&cfg.host.id, &cfg.host.name, "windows").unwrap();
    for st in &cfg.storages {
        db.upsert_storage(st, &cfg.host.id, StorageStatus::Online).unwrap();
    }
    let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
    let h_direct = hash_file(&p_direct, HashAlgorithm::Blake3, false).unwrap();
    let h_dup = hash_file(&p_keep, HashAlgorithm::Blake3, false).unwrap();
    db.upsert_scanned_batch(
        &[
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "direct.jpg".into(),
                file_name: "direct.jpg".into(),
                file_stem: "direct".into(),
                ext: "jpg".into(),
                byte_size: h_direct.bytes_read,
                mtime_ns: 100,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_direct.hash_hex,
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                metadata: None,
            },
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "keep.jpg".into(),
                file_name: "keep.jpg".into(),
                file_stem: "keep".into(),
                ext: "jpg".into(),
                byte_size: h_dup.bytes_read,
                mtime_ns: 100,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_dup.hash_hex.clone(),
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                metadata: None,
            },
            UpsertFileInput {
                storage_id: "ssd_hot".into(),
                rel_path: "dup.jpg".into(),
                file_name: "dup.jpg".into(),
                file_stem: "dup".into(),
                ext: "jpg".into(),
                byte_size: h_dup.bytes_read,
                mtime_ns: 100,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h_dup.hash_hex,
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                metadata: None,
            },
        ],
        run_id,
    )
    .unwrap();
    drop(db);

    // 1. Direct trash --put on direct.jpg
    let mk_trash = |put: bool,
                    target: Option<&str>,
                    quarantine: Option<&str>,
                    quarantine_all: bool,
                    dry_run: bool| TrashArgs {
        target: target.map(str::to_string),
        list: false,
        put,
        restore: None,
        restore_all: false,
        quarantine: quarantine.map(str::to_string),
        quarantine_all,
        to: None,
        rename_on_conflict: false,
        delete: None,
        clean: false,
        expired: false,
        file_ids: vec![],
        asset_ids: vec![],
        allow_last_copy: true,
        limit: 50,
        yes: true,
        dry_run,
    };
    cmd_trash(
        &cfg_path,
        &mk_trash(true, Some("ssd_hot:direct.jpg"), None, false, false),
        true,
        OutputFormat::Json,
    )
    .unwrap();

    // 2. Quarantine duplicate -> move to trash
    cmd_quarantine(
        &cfg_path,
        QuarantineOpts {
            list_only: false,
            duplicates: true,
            to_dir: None,
            storage_id: None,
            path_prefix: None,
            path_contains: None,
            path_regex: None,
            min_bytes: 0,
            limit: None,
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    cmd_quarantine_to_trash(&cfg_path, None, true, false, false, true, true, OutputFormat::Json)
        .unwrap();

    // 3. Dry-run trash --quarantine-all must not mutate DB or files
    cmd_trash(
        &cfg_path,
        &mk_trash(false, None, None, true, true),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    {
        let db = Database::open_read_only(&db_path).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        assert_eq!(db.list_trash_records(true, false, &now, None).unwrap().len(), 2);
        assert_eq!(db.list_quarantine_records(true, None).unwrap().len(), 0);
    }

    // 4. Execute trash --quarantine-all
    cmd_trash(
        &cfg_path,
        &mk_trash(false, None, None, true, false),
        true,
        OutputFormat::Json,
    )
    .unwrap();

    let db = Database::open_read_only(&db_path).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    assert_eq!(db.list_trash_records(true, false, &now, None).unwrap().len(), 0);
    let q_rows = db.list_quarantine_records(true, None).unwrap();
    assert_eq!(q_rows.len(), 2);
    // Quarantine-origin reason is unwrapped back to "duplicate"; direct-put becomes "trash:user_put"
    let reasons: Vec<&str> = q_rows.iter().map(|r| r.reason.as_str()).collect();
    assert!(reasons.contains(&"duplicate"), "got reasons: {reasons:?}");
    assert!(reasons.contains(&"trash:user_put"), "got reasons: {reasons:?}");
    for r in &q_rows {
        assert!(std::path::Path::new(&r.quarantine_path).is_file());
    }
    let j_entries = db
        .list_journal_entries(&JournalFilter {
            op_type: Some("trash_to_quarantine".into()),
            state: Some("committed".into()),
            incomplete_only: false,
            limit: None,
        })
        .unwrap();
    assert_eq!(j_entries.len(), 2);
}

#[test]
fn restore_supports_vault_to_external_to_and_rename_on_conflict() {
    use wing_photovault_core::hashing::hash_file;
    use wing_photovault_core::model::{HashAlgorithm, MediaKind};
    use wing_photovault_db::UpsertFileInput;

    let tmp = tempfile::tempdir().unwrap();
    let hot_root = tmp.path().join("hot");
    let bak_root = tmp.path().join("bak");
    let ext_root = tmp.path().join("external_rescue");
    std::fs::create_dir_all(&hot_root).unwrap();
    std::fs::create_dir_all(&bak_root).unwrap();
    std::fs::create_dir_all(&ext_root).unwrap();
    let db_path = tmp.path().join("catalog.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[general]
db_path = "{}"

[host]
id = "test-host"
name = "Test Host"

[[storages]]
id = "ssd_hot"
name = "Hot SSD"
root = "{}"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"

[[storages]]
id = "nas_bak"
name = "NAS Backup"
root = "{}"
tier = "backup"
media = "nas"
access_mode = "read_only"
backup_mode = "external"
"#,
            db_path.to_string_lossy().replace('\\', "\\\\"),
            hot_root.to_string_lossy().replace('\\', "\\\\"),
            bak_root.to_string_lossy().replace('\\', "\\\\"),
        ),
    )
    .unwrap();

    let p_a = hot_root.join("2026").join("IMG_A.jpg");
    let p_b = hot_root.join("2026").join("IMG_B.jpg");
    let p_c = hot_root.join("2026").join("IMG_C.jpg");
    std::fs::create_dir_all(p_a.parent().unwrap()).unwrap();
    std::fs::write(&p_a, b"photo-a-bytes").unwrap();
    std::fs::write(&p_b, b"photo-b-bytes").unwrap();
    std::fs::write(&p_c, b"photo-c-bytes").unwrap();

    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host(&cfg.host.id, &cfg.host.name, "windows").unwrap();
    for st in &cfg.storages {
        db.upsert_storage(st, &cfg.host.id, StorageStatus::Online).unwrap();
    }
    let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
    let mut batch = Vec::new();
    for (name, p) in [("IMG_A.jpg", &p_a), ("IMG_B.jpg", &p_b), ("IMG_C.jpg", &p_c)] {
        let h = hash_file(p, HashAlgorithm::Blake3, false).unwrap();
        batch.push(UpsertFileInput {
            storage_id: "ssd_hot".into(),
            rel_path: format!("2026/{name}"),
            file_name: name.into(),
            file_stem: name.trim_end_matches(".jpg").into(),
            ext: "jpg".into(),
            byte_size: h.bytes_read,
            mtime_ns: 100,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h.hash_hex,
            partial_hash: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            metadata: None,
        });
    }
    db.upsert_scanned_batch(&batch, run_id).unwrap();
    let orig_a_asset_id = db
        .get_file_conflict_detail("ssd_hot", "2026/IMG_A.jpg")
        .unwrap()
        .unwrap()
        .asset_id;
    drop(db);

    let mk_args = |put: bool,
                   target: Option<&str>,
                   restore: Option<&str>,
                   to: Option<&str>,
                   rename_on_conflict: bool| TrashArgs {
        target: target.map(str::to_string),
        list: false,
        put,
        restore: restore.map(str::to_string),
        restore_all: false,
        quarantine: None,
        quarantine_all: false,
        to: to.map(str::to_string),
        rename_on_conflict,
        delete: None,
        clean: false,
        expired: false,
        file_ids: vec![],
        asset_ids: vec![],
        allow_last_copy: true,
        limit: 50,
        yes: true,
        dry_run: false,
    };

    // Put all 3 into trash (ids 1, 2, 3)
    cmd_trash(&cfg_path, &mk_args(true, Some("ssd_hot:2026/IMG_A.jpg"), None, None, false), true, OutputFormat::Json).unwrap();
    cmd_trash(&cfg_path, &mk_args(true, Some("ssd_hot:2026/IMG_B.jpg"), None, None, false), true, OutputFormat::Json).unwrap();
    cmd_trash(&cfg_path, &mk_args(true, Some("ssd_hot:2026/IMG_C.jpg"), None, None, false), true, OutputFormat::Json).unwrap();

    // 1. Refuse restoring into protected backup storage (both `storage:path` and raw local path)
    assert!(cmd_trash(
        &cfg_path,
        &mk_args(false, None, Some("1"), Some("nas_bak:recovered/IMG_A.jpg"), false),
        true,
        OutputFormat::Json,
    )
    .is_err());
    let bak_raw = bak_root.join("IMG_A.jpg").to_string_lossy().into_owned();
    assert!(cmd_trash(
        &cfg_path,
        &mk_args(false, None, Some("1"), Some(&bak_raw), false),
        true,
        OutputFormat::Json,
    )
    .is_err());

    // 2. Restore #1 to Vault alternate path & filename -> updates DB and preserves Asset ID
    cmd_trash(
        &cfg_path,
        &mk_args(false, None, Some("1"), Some("ssd_hot:recovered/renamed_A.jpg"), false),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(hot_root.join("recovered").join("renamed_A.jpg").is_file());
    {
        let db = Database::open_read_only(&db_path).unwrap();
        let detail = db
            .get_file_conflict_detail("ssd_hot", "recovered/renamed_A.jpg")
            .unwrap()
            .expect("renamed Vault restore must be present in DB");
        assert_eq!(detail.presence, "present");
        assert_eq!(detail.asset_id, orig_a_asset_id);
    }

    // 3. Restore #2 to External directory -> file exported, DB `files` stays non-present
    let ext_str = ext_root.to_string_lossy().into_owned();
    cmd_trash(
        &cfg_path,
        &mk_args(false, None, Some("2"), Some(&ext_str), false),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(ext_root.join("IMG_B.jpg").is_file());
    assert_eq!(std::fs::read(ext_root.join("IMG_B.jpg")).unwrap(), b"photo-b-bytes");
    {
        let db = Database::open_read_only(&db_path).unwrap();
        let rec = db.get_trash_record(2).unwrap().unwrap();
        assert_eq!(rec.status, "restored");
        let detail = db
            .get_file_conflict_detail("ssd_hot", "2026/IMG_B.jpg")
            .unwrap()
            .unwrap();
        assert_ne!(detail.presence, "present");
    }

    // 4. Put a conflicting file at IMG_C's original path:
    //    - without --rename-on-conflict => Fail Closed error
    //    - with --rename-on-conflict => restores as IMG_C_restored.jpg without touching original
    std::fs::write(&p_c, b"newer-replacement-bytes").unwrap();
    assert!(cmd_trash(
        &cfg_path,
        &mk_args(false, None, Some("3"), None, false),
        true,
        OutputFormat::Json,
    )
    .is_err());
    assert_eq!(std::fs::read(&p_c).unwrap(), b"newer-replacement-bytes");

    cmd_trash(
        &cfg_path,
        &mk_args(false, None, Some("3"), None, true),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    let p_c_restored = hot_root.join("2026").join("IMG_C_restored.jpg");
    assert!(p_c_restored.is_file());
    assert_eq!(std::fs::read(&p_c_restored).unwrap(), b"photo-c-bytes");
    assert_eq!(std::fs::read(&p_c).unwrap(), b"newer-replacement-bytes");
    {
        let db = Database::open_read_only(&db_path).unwrap();
        let detail = db
            .get_file_conflict_detail("ssd_hot", "2026/IMG_C_restored.jpg")
            .unwrap()
            .expect("conflict-renamed restore must be registered in DB");
        assert_eq!(detail.presence, "present");
    }

    // 5. Also verify quarantine --restore with --rename-on-conflict and --to external
    cmd_trash(
        &cfg_path,
        &mk_args(true, Some("ssd_hot:recovered/renamed_A.jpg"), None, None, false),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    // Move trash #4 -> quarantine #1
    cmd_trash(
        &cfg_path,
        &TrashArgs {
            target: None,
            list: false,
            put: false,
            restore: None,
            restore_all: false,
            quarantine: Some("4".into()),
            quarantine_all: false,
            to: None,
            rename_on_conflict: false,
            delete: None,
            clean: false,
            expired: false,
            file_ids: vec![],
            asset_ids: vec![],
            allow_last_copy: false,
            limit: 50,
            yes: true,
            dry_run: false,
        },
        true,
        OutputFormat::Json,
    )
    .unwrap();
    let ext_q_file = ext_root.join("from_quarantine.jpg").to_string_lossy().into_owned();
    cmd_restore(
        &cfg_path,
        Some("1"),
        false,
        Some(&ext_q_file),
        false,
        false,
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(ext_root.join("from_quarantine.jpg").is_file());
    assert_eq!(
        std::fs::read(ext_root.join("from_quarantine.jpg")).unwrap(),
        b"photo-a-bytes"
    );
}

#[test]
fn backup_supports_wildcard_targets_path_and_path_regex() {
    use wing_photovault_core::hashing::hash_file;
    use wing_photovault_core::model::{HashAlgorithm, MediaKind};
    use wing_photovault_db::UpsertFileInput;

    let tmp = tempfile::tempdir().unwrap();
    let hot_root = tmp.path().join("hot");
    let bak_root = tmp.path().join("bak");
    let restore_root = tmp.path().join("restore");
    std::fs::create_dir_all(&hot_root).unwrap();
    std::fs::create_dir_all(&bak_root).unwrap();
    std::fs::create_dir_all(&restore_root).unwrap();
    let db_path = tmp.path().join("catalog.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[general]
db_path = "{}"

[host]
id = "test-host"
name = "Test Host"

[[storages]]
id = "ssd_hot"
name = "Hot SSD"
root = "{}"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"

[[storages]]
id = "nas_bak"
name = "Managed Backup"
root = "{}"
tier = "backup"
media = "nas"
access_mode = "managed"
backup_mode = "managed"
failure_domain = "nas_a"

[[storages]]
id = "hdd_restore"
name = "Restore Target"
root = "{}"
tier = "archive"
media = "hdd"
access_mode = "managed"
backup_mode = "none"
"#,
            db_path.to_string_lossy().replace('\\', "\\\\"),
            hot_root.to_string_lossy().replace('\\', "\\\\"),
            bak_root.to_string_lossy().replace('\\', "\\\\"),
            restore_root.to_string_lossy().replace('\\', "\\\\"),
        ),
    )
    .unwrap();

    let files_spec = [
        ("2026/2026_12_01_Tsuiki/IMG_0001.CR3", b"tsuiki-raw-bytes".as_slice(), MediaKind::Raw, "cr3"),
        ("2026/2026_11_15_Nyutabaru/IMG_0002.JPG", b"nyuta-jpg-bytes".as_slice(), MediaKind::Image, "jpeg"),
        ("2026/2026_11_15_Nyutabaru/IMG_0003.CR3", b"nyuta-raw-bytes".as_slice(), MediaKind::Raw, "cr3"),
        ("2026/event_z/IMG_0080.jpg", b"eventz-80-bytes".as_slice(), MediaKind::Image, "jpeg"),
        ("2026/event_z/IMG_0010.jpg", b"eventz-10-bytes".as_slice(), MediaKind::Image, "jpeg"),
    ];

    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host(&cfg.host.id, &cfg.host.name, "windows").unwrap();
    for st in &cfg.storages {
        db.upsert_storage(st, &cfg.host.id, StorageStatus::Online).unwrap();
    }
    let run_id = db.start_scan_run("ssd_hot", "full").unwrap();
    let mut batch = Vec::new();
    for (rel, bytes, mk, fmt) in files_spec {
        let abs = hot_root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, bytes).unwrap();
        let h = hash_file(&abs, HashAlgorithm::Blake3, false).unwrap();
        let fname = rel.rsplit('/').next().unwrap();
        let (stem, ext) = fname.rsplit_once('.').unwrap();
        batch.push(UpsertFileInput {
            storage_id: "ssd_hot".into(),
            rel_path: rel.into(),
            file_name: fname.into(),
            file_stem: stem.into(),
            ext: ext.to_ascii_lowercase(),
            byte_size: h.bytes_read,
            mtime_ns: 100,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h.hash_hex,
            partial_hash: None,
            media_kind: mk,
            format: fmt.into(),
            role: FileRole::Original,
            metadata: None,
        });
    }
    db.upsert_scanned_batch(&batch, run_id).unwrap();
    drop(db);

    let mk_backup = |target: Option<&str>,
                     path_contains: Option<&str>,
                     path_regex: Option<&str>,
                     restore: Option<&str>,
                     to: Option<&str>| BackupArgs {
        target: target.map(str::to_string),
        path_contains: path_contains.map(str::to_string),
        path_regex: path_regex.map(str::to_string),
        to: to.map(str::to_string),
        restore: restore.map(str::to_string),
        date: None,
        since: None,
        until: None,
        skip_exported: false,
        no_sidecars: false,
        limit: 0,
        cooldown_every: 0,
        cooldown_secs: 0,
        ac_power_only: false,
        yes: true,
        dry_run: false,
    };

    // 1. `<storage>:<wildcard_pattern>` matches Tsuiki folder only
    cmd_backup(
        &cfg_path,
        &mk_backup(Some("ssd_hot:2026/*Tsuiki*"), None, None, None, None),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(bak_root.join("2026/2026_12_01_Tsuiki/IMG_0001.CR3").is_file());
    assert!(!bak_root.join("2026/2026_11_15_Nyutabaru/IMG_0002.JPG").exists());

    // 2. `<storage>:<exact_file>` matches single file only
    cmd_backup(
        &cfg_path,
        &mk_backup(
            Some("ssd_hot:2026/2026_11_15_Nyutabaru/IMG_0002.JPG"),
            None,
            None,
            None,
            None,
        ),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(bak_root.join("2026/2026_11_15_Nyutabaru/IMG_0002.JPG").is_file());
    assert!(!bak_root.join("2026/2026_11_15_Nyutabaru/IMG_0003.CR3").exists());

    // 3. `--path "*.CR3"` without storage target syncs remaining unbacked CR3
    cmd_backup(
        &cfg_path,
        &mk_backup(None, Some("*.CR3"), None, None, None),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(bak_root.join("2026/2026_11_15_Nyutabaru/IMG_0003.CR3").is_file());
    assert!(!bak_root.join("2026/event_z/IMG_0080.jpg").exists());

    // 4. `--path-regex` syncs only IMG_0080.jpg (not IMG_0010.jpg)
    cmd_backup(
        &cfg_path,
        &mk_backup(None, None, Some(r"event_z/IMG_00[89]0\.jpg"), None, None),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(bak_root.join("2026/event_z/IMG_0080.jpg").is_file());
    assert!(!bak_root.join("2026/event_z/IMG_0010.jpg").exists());

    // 5. `--restore` (auto) + `--path Tsuiki` restores Tsuiki from backup automatically
    cmd_backup(
        &cfg_path,
        &mk_backup(None, Some("Tsuiki"), None, Some("auto"), Some("hdd_restore")),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(restore_root.join("2026/2026_12_01_Tsuiki/IMG_0001.CR3").is_file());
    assert!(!restore_root.join("2026/2026_11_15_Nyutabaru/IMG_0002.JPG").exists());

    // 6. `--restore nas_bak:2026/*Nyutabaru*` restores Nyutabaru via wildcard target
    cmd_backup(
        &cfg_path,
        &mk_backup(
            None,
            None,
            None,
            Some("nas_bak:2026/*Nyutabaru*"),
            Some("hdd_restore"),
        ),
        true,
        OutputFormat::Json,
    )
    .unwrap();
    assert!(restore_root.join("2026/2026_11_15_Nyutabaru/IMG_0002.JPG").is_file());
    assert!(restore_root.join("2026/2026_11_15_Nyutabaru/IMG_0003.CR3").is_file());
    assert!(!restore_root.join("2026/event_z/IMG_0080.jpg").exists());
}

#[test]
fn issue18_quarantine_restore_refuses_self_copy_and_dry_run_never_mutates() {
    use wing_photovault_core::hashing::hash_file;
    use wing_photovault_core::model::{HashAlgorithm, MediaKind};
    use wing_photovault_db::UpsertFileInput;

    let tmp = tempfile::tempdir().unwrap();
    let hot_root = tmp.path().join("hot");
    std::fs::create_dir_all(&hot_root).unwrap();
    let db_path = tmp.path().join("catalog.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[general]
db_path = "{}"

[host]
id = "test-host"
name = "Test Host"

[[storages]]
id = "hot_test"
name = "Hot SSD"
root = "{}"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"
"#,
            db_path.to_string_lossy().replace('\\', "\\\\"),
            hot_root.to_string_lossy().replace('\\', "\\\\"),
        ),
    )
    .unwrap();

    let p_a = hot_root.join("a.jpg");
    std::fs::write(&p_a, b"12345678").unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host(&cfg.host.id, &cfg.host.name, "windows").unwrap();
    for st in &cfg.storages {
        db.upsert_storage(st, &cfg.host.id, StorageStatus::Online).unwrap();
    }
    let run_id = db.start_scan_run("hot_test", "full").unwrap();
    let h = hash_file(&p_a, HashAlgorithm::Blake3, false).unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "hot_test".into(),
            rel_path: "a.jpg".into(),
            file_name: "a.jpg".into(),
            file_stem: "a".into(),
            ext: "jpg".into(),
            byte_size: h.bytes_read,
            mtime_ns: 100,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h.hash_hex,
            partial_hash: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            metadata: None,
        }],
        run_id,
    )
    .unwrap();
    drop(db);

    // Move last copy: hot -> trash -> quarantine
    let mk_trash = |put: bool, target: Option<&str>, quarantine: Option<&str>| TrashArgs {
        target: target.map(str::to_string),
        list: false,
        put,
        restore: None,
        restore_all: false,
        quarantine: quarantine.map(str::to_string),
        quarantine_all: false,
        to: None,
        rename_on_conflict: false,
        delete: None,
        clean: false,
        expired: false,
        file_ids: vec![],
        asset_ids: vec![],
        allow_last_copy: true,
        limit: 50,
        yes: true,
        dry_run: false,
    };
    cmd_trash(&cfg_path, &mk_trash(true, Some("hot_test:a.jpg"), None), true, OutputFormat::Json)
        .unwrap();
    cmd_trash(&cfg_path, &mk_trash(false, None, Some("1")), true, OutputFormat::Json).unwrap();

    let q_path = {
        let db = Database::open_read_only(&db_path).unwrap();
        let rows = db.list_quarantine_records(true, None).unwrap();
        assert_eq!(rows.len(), 1);
        PathBuf::from(&rows[0].quarantine_path)
    };
    assert!(q_path.is_file());
    let q_path_str = q_path.to_string_lossy().into_owned();

    // 1. Self-restore via exact same path: dry-run succeeds with preview error & never mutates;
    //    apply MUST fail and MUST NOT delete the quarantined file.
    cmd_restore(&cfg_path, Some("1"), false, Some(&q_path_str), false, true, true, OutputFormat::Json)
        .unwrap();
    assert!(q_path.is_file(), "dry-run self-restore must not delete source");
    assert!(
        cmd_restore(&cfg_path, Some("1"), false, Some(&q_path_str), false, false, true, OutputFormat::Json)
            .is_err()
    );
    assert!(q_path.is_file(), "apply self-restore must NOT delete the last remaining copy");
    {
        let db = Database::open_read_only(&db_path).unwrap();
        assert_eq!(db.get_quarantine_record(1).unwrap().unwrap().status, "quarantined");
    }

    // 2. Alias path resolving to the same file (via `.` segment) must also be refused
    let alias_path = q_path
        .parent()
        .unwrap()
        .join(".")
        .join(q_path.file_name().unwrap());
    let alias_str = alias_path.to_string_lossy().into_owned();
    assert!(
        cmd_restore(&cfg_path, Some("1"), false, Some(&alias_str), false, false, true, OutputFormat::Json)
            .is_err()
    );
    assert!(q_path.is_file());

    // 3. Distinct destination file with identical content: dry-run MUST NOT attempt DB write or delete;
    //    apply succeeds and leaves the distinct destination intact.
    let distinct_dst = hot_root.join("distinct_same_content.jpg");
    std::fs::write(&distinct_dst, b"12345678").unwrap();
    let distinct_str = distinct_dst.to_string_lossy().into_owned();
    cmd_restore(&cfg_path, Some("1"), false, Some(&distinct_str), false, true, true, OutputFormat::Json)
        .unwrap();
    assert!(q_path.is_file(), "dry-run with identical distinct destination must not delete source");
    cmd_restore(&cfg_path, Some("1"), false, Some(&distinct_str), false, false, true, OutputFormat::Json)
        .unwrap();
    assert!(distinct_dst.is_file());
    assert_eq!(std::fs::read(&distinct_dst).unwrap(), b"12345678");
    assert!(!q_path.exists());
}

#[test]
fn issue19_restore_refuses_nested_and_overlapping_protected_backup_roots() {
    use wing_photovault_core::hashing::hash_file;
    use wing_photovault_core::model::{HashAlgorithm, MediaKind};
    use wing_photovault_db::UpsertFileInput;

    for reverse_order in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let hot_root = tmp.path().join("hot");
        let nested_bak_root = hot_root.join("protected-backup");
        std::fs::create_dir_all(&nested_bak_root).unwrap();
        let db_path = tmp.path().join("catalog.db");
        Database::create_new(&db_path).unwrap();
        let cfg_path = tmp.path().join("wing-photovault.toml");

        let hot_toml = format!(
            r#"
[[storages]]
id = "hot_test"
name = "Hot SSD"
root = "{}"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"
"#,
            hot_root.to_string_lossy().replace('\\', "\\\\")
        );
        let bak_toml = format!(
            r#"
[[storages]]
id = "backup_test"
name = "Nested Protected Backup"
root = "{}"
tier = "backup"
media = "nas"
access_mode = "read_only"
backup_mode = "external"
"#,
            nested_bak_root.to_string_lossy().replace('\\', "\\\\")
        );
        let storages_block = if reverse_order {
            format!("{bak_toml}\n{hot_toml}")
        } else {
            format!("{hot_toml}\n{bak_toml}")
        };
        std::fs::write(
            &cfg_path,
            format!(
                "[general]\ndb_path = \"{}\"\n\n[host]\nid = \"test-host\"\nname = \"Test Host\"\n{storages_block}",
                db_path.to_string_lossy().replace('\\', "\\\\")
            ),
        )
        .unwrap();

        let p_a = hot_root.join("a.jpg");
        std::fs::write(&p_a, b"nested-test-bytes").unwrap();
        let cfg = Config::load(&cfg_path).unwrap();
        let db = Database::open(&db_path).unwrap();
        db.upsert_host(&cfg.host.id, &cfg.host.name, "windows").unwrap();
        for st in &cfg.storages {
            db.upsert_storage(st, &cfg.host.id, StorageStatus::Online).unwrap();
        }
        let run_id = db.start_scan_run("hot_test", "full").unwrap();
        let h = hash_file(&p_a, HashAlgorithm::Blake3, false).unwrap();
        db.upsert_scanned_batch(
            &[UpsertFileInput {
                storage_id: "hot_test".into(),
                rel_path: "a.jpg".into(),
                file_name: "a.jpg".into(),
                file_stem: "a".into(),
                ext: "jpg".into(),
                byte_size: h.bytes_read,
                mtime_ns: 100,
                ctime_ns: None,
                hash_algo: HashAlgorithm::Blake3,
                hash_hex: h.hash_hex,
                partial_hash: None,
                media_kind: MediaKind::Image,
                format: "jpeg".into(),
                role: FileRole::Original,
                metadata: None,
            }],
            run_id,
        )
        .unwrap();
        drop(db);

        // Put into trash
        let mk_trash = |put: bool, target: Option<&str>, restore: Option<&str>, to: Option<&str>| TrashArgs {
            target: target.map(str::to_string),
            list: false,
            put,
            restore: restore.map(str::to_string),
            restore_all: false,
            quarantine: None,
            quarantine_all: false,
            to: to.map(str::to_string),
            rename_on_conflict: false,
            delete: None,
            clean: false,
            expired: false,
            file_ids: vec![],
            asset_ids: vec![],
            allow_last_copy: true,
            limit: 50,
            yes: true,
            dry_run: false,
        };
        cmd_trash(&cfg_path, &mk_trash(true, Some("hot_test:a.jpg"), None, None), true, OutputFormat::Json)
            .unwrap();

        // 1. Absolute path inside nested protected backup must be refused regardless of config order
        let nested_dst = nested_bak_root.join("restored.jpg");
        let nested_dst_str = nested_dst.to_string_lossy().into_owned();
        assert!(
            cmd_trash(&cfg_path, &mk_trash(false, None, Some("1"), Some(&nested_dst_str)), true, OutputFormat::Json)
                .is_err(),
            "reverse_order={reverse_order}: absolute path inside nested protected backup must fail"
        );
        assert!(!nested_dst.exists());

        // 2. Explicit `hot_test:protected-backup/restored.jpg` bypass attempt must also be refused
        assert!(
            cmd_trash(
                &cfg_path,
                &mk_trash(false, None, Some("1"), Some("hot_test:protected-backup/restored.jpg")),
                true,
                OutputFormat::Json
            )
            .is_err(),
            "reverse_order={reverse_order}: explicit hot_test:protected-backup/... must fail"
        );
        assert!(!nested_dst.exists());
    }
}

#[test]
fn issue20_trash_to_quarantine_enforces_volume_id_on_both_source_and_destination() {
    use wing_photovault_core::hashing::hash_file;
    use wing_photovault_core::model::{HashAlgorithm, MediaKind};
    use wing_photovault_db::UpsertFileInput;

    let tmp = tempfile::tempdir().unwrap();
    let hot_root = tmp.path().join("hot");
    let q_root = tmp.path().join("q_drive");
    std::fs::create_dir_all(&hot_root).unwrap();
    std::fs::create_dir_all(&q_root).unwrap();
    std::fs::write(hot_root.join(".wing-volume-id"), "EXPECTED-HOT\n").unwrap();
    std::fs::write(q_root.join(".wing-volume-id"), "WRONG-Q\n").unwrap();

    let db_path = tmp.path().join("catalog.db");
    Database::create_new(&db_path).unwrap();
    let cfg_path = tmp.path().join("wing-photovault.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[general]
db_path = "{}"

[host]
id = "test-host"
name = "Test Host"

[[storages]]
id = "hot_test"
name = "Hot SSD"
root = "{}"
tier = "hot"
media = "nvme"
access_mode = "managed"
backup_mode = "none"
volume_id = "EXPECTED-HOT"

[[storages]]
id = "q_test"
name = "Removable Quarantine"
root = "{}"
tier = "quarantine"
media = "removable"
access_mode = "managed"
backup_mode = "none"
volume_id = "EXPECTED-Q"
"#,
            db_path.to_string_lossy().replace('\\', "\\\\"),
            hot_root.to_string_lossy().replace('\\', "\\\\"),
            q_root.to_string_lossy().replace('\\', "\\\\"),
        ),
    )
    .unwrap();

    let p_a = hot_root.join("a.jpg");
    std::fs::write(&p_a, b"volid-test-bytes").unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let db = Database::open(&db_path).unwrap();
    db.upsert_host(&cfg.host.id, &cfg.host.name, "windows").unwrap();
    for st in &cfg.storages {
        db.upsert_storage(st, &cfg.host.id, StorageStatus::Online).unwrap();
    }
    let run_id = db.start_scan_run("hot_test", "full").unwrap();
    let h = hash_file(&p_a, HashAlgorithm::Blake3, false).unwrap();
    db.upsert_scanned_batch(
        &[UpsertFileInput {
            storage_id: "hot_test".into(),
            rel_path: "a.jpg".into(),
            file_name: "a.jpg".into(),
            file_stem: "a".into(),
            ext: "jpg".into(),
            byte_size: h.bytes_read,
            mtime_ns: 100,
            ctime_ns: None,
            hash_algo: HashAlgorithm::Blake3,
            hash_hex: h.hash_hex,
            partial_hash: None,
            media_kind: MediaKind::Image,
            format: "jpeg".into(),
            role: FileRole::Original,
            metadata: None,
        }],
        run_id,
    )
    .unwrap();
    drop(db);

    let mk_args = |put: bool, target: Option<&str>, quarantine: Option<&str>, dry_run: bool| TrashArgs {
        target: target.map(str::to_string),
        list: false,
        put,
        restore: None,
        restore_all: false,
        quarantine: quarantine.map(str::to_string),
        quarantine_all: false,
        to: None,
        rename_on_conflict: false,
        delete: None,
        clean: false,
        expired: false,
        file_ids: vec![],
        asset_ids: vec![],
        allow_last_copy: true,
        limit: 50,
        yes: true,
        dry_run,
    };
    cmd_trash(&cfg_path, &mk_args(true, Some("hot_test:a.jpg"), None, false), true, OutputFormat::Json)
        .unwrap();

    // 1. Destination volume_id mismatch -> refused, nothing written to q_root
    assert!(
        cmd_trash(&cfg_path, &mk_args(false, None, Some("1"), false), true, OutputFormat::Json)
            .is_err()
    );
    assert!(!q_root.join("hot_test/a.jpg").exists());

    // 2. Destination marker missing -> refused
    std::fs::remove_file(q_root.join(".wing-volume-id")).unwrap();
    assert!(
        cmd_trash(&cfg_path, &mk_args(false, None, Some("1"), false), true, OutputFormat::Json)
            .is_err()
    );
    assert!(!q_root.join("hot_test/a.jpg").exists());

    // 3. Fix destination marker, break source marker -> refused
    std::fs::write(q_root.join(".wing-volume-id"), "EXPECTED-Q\n").unwrap();
    std::fs::write(hot_root.join(".wing-volume-id"), "WRONG-HOT\n").unwrap();
    assert!(
        cmd_trash(&cfg_path, &mk_args(false, None, Some("1"), false), true, OutputFormat::Json)
            .is_err()
    );
    assert!(!q_root.join("hot_test/a.jpg").exists());

    // 4. Both markers match -> succeeds
    std::fs::write(hot_root.join(".wing-volume-id"), "EXPECTED-HOT\n").unwrap();
    cmd_trash(&cfg_path, &mk_args(false, None, Some("1"), false), true, OutputFormat::Json)
        .unwrap();
    assert!(q_root.join("hot_test/a.jpg").is_file());
}

#[test]
fn d0_catalog_preservation_and_unsupported_schema_rejection() {
    use crate::commands::status::cmd_status;

    let dir = tempdir().unwrap();
    let hot_root = dir.path().join("hot");
    std::fs::create_dir_all(&hot_root).unwrap();
    let catalog_db = dir.path().join("wing-photovault.db");
    let snap_db = dir.path().join("backups").join("catalog-snapshot.db");
    let cfg_path = dir.path().join("wing-photovault.toml");

    let write_cfg = |db_target: &Path| {
        let db_toml = db_target.to_string_lossy().replace('\\', "\\\\");
        let root_toml = hot_root.to_string_lossy().replace('\\', "\\\\");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
[host]
id = "d0-test-pc"
name = "D0 Test PC"

[general]
db_path = "{db_toml}"

[[storages]]
id = "hot_test"
root = "{root_toml}"
media = "nvme"
tier = "hot"
"#
            ),
        )
        .unwrap();
    };

    // 1. Dedicated copy: init -> backup snapshot -> status -> restore dry-run & apply
    write_cfg(&catalog_db);
    cmd_init(&cfg_path, false, OutputFormat::Json).unwrap();
    cmd_db_backup(
        &cfg_path,
        DbBackupOpts {
            output: Some(&snap_db),
            keep: 5,
            mirror: false,
            mirror_storage: None,
            dry_run: false,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(snap_db.is_file());
    cmd_status(&cfg_path, true, OutputFormat::Json).unwrap();

    // Restore dry-run then apply into a fresh copy target
    let restored_db = dir.path().join("restored-catalog.db");
    write_cfg(&restored_db);
    cmd_db_restore(
        &cfg_path,
        DbRestoreOpts {
            backup_db: &snap_db,
            to_db: None,
            config_from: None,
            dry_run: true,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(!restored_db.exists());
    cmd_db_restore(
        &cfg_path,
        DbRestoreOpts {
            backup_db: &snap_db,
            to_db: None,
            config_from: None,
            dry_run: false,
        },
        OutputFormat::Json,
    )
    .unwrap();
    assert!(restored_db.is_file());
    cmd_status(&cfg_path, true, OutputFormat::Json).unwrap();

    // 2. Patch SQLite header user_version (offset 60..64 BE i32) on standalone snapshot copies
    //    to simulate v10 (10), prototype (1003), and unknown (99) generations.
    let base_bytes = std::fs::read(&snap_db).unwrap();
    assert!(base_bytes.len() >= 100);

    for (label, user_version, expected_substr) in [
        ("v10", 10i32, "v10"),
        ("proto1003", 1003i32, "user_version=1003"),
        ("unknown99", 99i32, "user_version=99"),
    ] {
        let mut patched = base_bytes.clone();
        patched[60..64].copy_from_slice(&user_version.to_be_bytes());
        let bad_db = dir.path().join(format!("{label}.db"));
        std::fs::write(&bad_db, &patched).unwrap();

        write_cfg(&bad_db);

        // Read-only CLI path (`db status`) must reject without mutating or creating sidecars.
        let err_ro = cmd_status(&cfg_path, true, OutputFormat::Json).unwrap_err();
        let msg_ro = format!("{err_ro:#}");
        assert!(
            msg_ro.contains("Unsupported database schema") && msg_ro.contains(expected_substr),
            "unexpected status error for {label}: {msg_ro}"
        );
        assert_eq!(std::fs::read(&bad_db).unwrap(), patched);
        for ext in ["-wal", "-shm", "-journal"] {
            let mut side = bad_db.as_os_str().to_owned();
            side.push(ext);
            assert!(!Path::new(&side).exists(), "sidecar {ext} created for {label}");
        }

        // Read-write CLI path (`db init`) must reject without mutating or creating sidecars.
        let err_rw = cmd_init(&cfg_path, false, OutputFormat::Json).unwrap_err();
        let msg_rw = format!("{err_rw:#}");
        assert!(
            msg_rw.contains("Unsupported database schema") && msg_rw.contains(expected_substr),
            "unexpected init error for {label}: {msg_rw}"
        );
        assert_eq!(std::fs::read(&bad_db).unwrap(), patched);
        for ext in ["-wal", "-shm", "-journal"] {
            let mut side = bad_db.as_os_str().to_owned();
            side.push(ext);
            assert!(!Path::new(&side).exists(), "sidecar {ext} created for {label}");
        }

        // `db restore` from an unsupported snapshot must also fail closed.
        write_cfg(&restored_db);
        let err_restore = cmd_db_restore(
            &cfg_path,
            DbRestoreOpts {
                backup_db: &bad_db,
                to_db: None,
                config_from: None,
                dry_run: true,
            },
            OutputFormat::Json,
        )
        .unwrap_err();
        let msg_restore = format!("{err_restore:#}");
        assert!(
            msg_restore.contains("Unsupported database schema")
                && msg_restore.contains(expected_substr),
            "unexpected restore error for {label}: {msg_restore}"
        );
        assert_eq!(std::fs::read(&bad_db).unwrap(), patched);
    }
}

#[test]
fn human_bytes_preserves_units_and_rounding() {
    for (bytes, expected) in [
        (0, "0 B"),
        (999, "999 B"),
        (1_000, "1.00 KB"),
        (1_024, "1.02 KB"),
        (999_999, "1000.00 KB"),
        (1_000_000, "1.00 MB"),
        (1_000_000_000, "1.00 GB"),
        (1_000_000_000_000, "1.00 TB"),
    ] {
        assert_eq!(human_bytes(bytes), expected, "{bytes}");
    }
}

#[test]
fn missing_status_accepts_csv_and_repeated_options() {
    use wing_photovault_db::MissingStatus::{Known, Unverified};
    for args in [
        vec!["wingpv", "missing", "--status", "known,unverified"],
        vec!["wingpv", "missing", "--status", "known", "--status", "unverified"],
    ] {
        let cli = Cli::try_parse_from(args).unwrap();
        let Commands::Missing { status, .. } = cli.command else { panic!("expected missing") };
        assert_eq!(status, [Known, Unverified]);
    }
    for bad in ["unknown", "known,", "lost,bad"] {
        assert!(Cli::try_parse_from(["wingpv", "missing", "--status", bad]).is_err());
    }
}
