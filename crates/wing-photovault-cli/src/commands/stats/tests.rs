use super::*;
use std::cell::Cell;
use std::path::PathBuf;

use crate::cli::{CoverageMetric, StatsArgs, StatsSubcommand};
use wing_photovault_core::config::StatsConfig;
use wing_photovault_core::coverage_svg::{render_coverage_svg, CoverageSvgMetric};
use wing_photovault_core::timeline_svg::render_timeline_svg;
use wing_photovault_db::{
    BucketCount, Database, GearHistoryReport, GearTimelineRow, StatsReport,
    StorageCoverageReport, StorageCoverageSegment, StorageCoverageStorage, YearStatsRow,
};

#[test]
fn summary_cache_loader_handles_hit_miss_no_cache_generation_and_save_failure() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("stats_cache_test.db");
    let db_rw = Database::create_new(&db_path).unwrap();
    let gen0 = db_rw.catalog_generation().unwrap();

    let db_ro = Database::open_read_only(&db_path).unwrap();
    let loader = SummaryCacheLoader {
        db: &db_ro,
        db_path: &db_path,
        db_gen: gen0,
        no_cache: false,
        quiet: true,
    };

    // 1. Cache miss -> computes once and caches at db_path
    let calls = Cell::new(0usize);
    let v1: String = loader
        .load_or_compute("test:key", "テスト", || {
            calls.set(calls.get() + 1);
            Ok("val-gen0".to_string())
        })
        .unwrap();
    assert_eq!(v1, "val-gen0");
    assert_eq!(calls.get(), 1);

    // 2. Cache hit -> returns cached value without invoking compute
    let v2: String = loader
        .load_or_compute("test:key", "テスト", || {
            calls.set(calls.get() + 1);
            Ok("should-not-run".to_string())
        })
        .unwrap();
    assert_eq!(v2, "val-gen0");
    assert_eq!(calls.get(), 1);

    // 3. no_cache = true -> bypasses cache and does not overwrite cached value
    let no_cache_loader = SummaryCacheLoader {
        db: &db_ro,
        db_path: &db_path,
        db_gen: gen0,
        no_cache: true,
        quiet: true,
    };
    let v3: String = no_cache_loader
        .load_or_compute("test:key", "テスト", || {
            calls.set(calls.get() + 1);
            Ok("fresh-no-cache".to_string())
        })
        .unwrap();
    assert_eq!(v3, "fresh-no-cache");
    assert_eq!(calls.get(), 2);
    assert_eq!(
        db_ro.read_summary_cache::<String>("test:key").unwrap().as_deref(),
        Some("val-gen0")
    );

    // 4. Generation bump -> old cache entry is missed; recomputed and saved under new generation
    let gen1 = db_rw.bump_catalog_generation().unwrap();
    let loader_gen1 = SummaryCacheLoader {
        db: &db_ro,
        db_path: &db_path,
        db_gen: gen1,
        no_cache: false,
        quiet: true,
    };
    let v4: String = loader_gen1
        .load_or_compute("test:key", "テスト", || {
            calls.set(calls.get() + 1);
            Ok("val-gen1".to_string())
        })
        .unwrap();
    assert_eq!(v4, "val-gen1");
    assert_eq!(calls.get(), 3);
    assert_eq!(
        db_ro.read_summary_cache::<String>("test:key").unwrap().as_deref(),
        Some("val-gen1")
    );

    // 5. Save failure (non-existent parent directory) -> best-effort ignored, computed result returned
    let bad_path = dir.path().join("missing_dir").join("cannot_open.db");
    let bad_save_loader = SummaryCacheLoader {
        db: &db_ro,
        db_path: &bad_path,
        db_gen: gen1,
        no_cache: false,
        quiet: true,
    };
    let v5: String = bad_save_loader
        .load_or_compute("test:unsaved", "テスト", || Ok("computed-despite-save-err".to_string()))
        .unwrap();
    assert_eq!(v5, "computed-despite-save-err");
}

#[test]
fn stats_request_from_cli_args_maps_all_categories_and_defaults() {
    // 1. Summary (no subcommand)
    let summary = StatsRequest::from_cli_args(
        StatsArgs {
            subcommand: None,
            percent: true,
            year: Some("2025".into()),
            camera: None,
            lens: None,
            no_cache: true,
        },
        true,
    );
    assert_eq!(summary.category, StatsCategory::Summary);
    assert!(summary.common.show_percent);
    assert!(summary.common.no_cache);
    assert!(!summary.show_by_domain());
    assert!(!summary.show_by_camera());
    assert!(!summary.show_by_year());

    // 2. Storage default (no flags -> domain + format + coverage all enabled)
    let st_def = StatsRequest::from_cli_args(
        StatsArgs {
            subcommand: Some(StatsSubcommand::Storage {
                by_domain: false,
                by_format: false,
                coverage: false,
                coverage_metric: CoverageMetric::Assets,
                export_svg: None,
            }),
            percent: false,
            year: None,
            camera: None,
            lens: None,
            no_cache: false,
        },
        false,
    );
    assert!(st_def.show_by_domain());
    assert!(st_def.show_by_format());
    assert!(st_def.show_coverage());
    assert!(!st_def.coverage_by_bytes());

    // 3. Storage specific flag (only coverage + bytes + SVG)
    let st_cov = StatsRequest::from_cli_args(
        StatsArgs {
            subcommand: Some(StatsSubcommand::Storage {
                by_domain: false,
                by_format: false,
                coverage: true,
                coverage_metric: CoverageMetric::Bytes,
                export_svg: Some(PathBuf::from("cov.svg")),
            }),
            percent: false,
            year: None,
            camera: None,
            lens: None,
            no_cache: false,
        },
        false,
    );
    assert!(!st_cov.show_by_domain());
    assert!(!st_cov.show_by_format());
    assert!(st_cov.show_coverage());
    assert!(st_cov.coverage_by_bytes());
    assert_eq!(st_cov.export_coverage_svg(), Some(Path::new("cov.svg")));

    // 4. Gear
    let gear = StatsRequest::from_cli_args(
        StatsArgs {
            subcommand: Some(StatsSubcommand::Gear {
                history: true,
                cost: true,
                split_extenders: true,
                export_svg: Some(PathBuf::from("tl.svg")),
                min_shots: 50,
                exclude_camera: vec!["iPhone".into()],
            }),
            percent: true,
            year: None,
            camera: Some("R5".into()),
            lens: None,
            no_cache: false,
        },
        false,
    );
    assert!(gear.show_by_camera());
    assert!(gear.show_by_lens());
    assert!(gear.show_gear_history());
    assert!(gear.show_cost_per_shot());
    assert!(gear.split_extenders());
    assert_eq!(gear.min_shots(), 50);
    assert_eq!(gear.exclude_camera(), &["iPhone".to_string()]);
    assert_eq!(gear.export_timeline_svg(), Some(Path::new("tl.svg")));
    assert!(gear.to_db_filter().split_extenders);

    // 5. Photos default vs focal_35mm only
    let photos_def = StatsRequest::from_cli_args(
        StatsArgs {
            subcommand: Some(StatsSubcommand::Photos {
                by_year: false,
                focal: false,
                focal_35mm: false,
            }),
            percent: false,
            year: None,
            camera: None,
            lens: None,
            no_cache: false,
        },
        false,
    );
    assert!(photos_def.show_by_year());
    assert!(photos_def.show_focal_dist());
    assert!(!photos_def.show_focal_35mm());

    let photos_35 = StatsRequest::from_cli_args(
        StatsArgs {
            subcommand: Some(StatsSubcommand::Photos {
                by_year: false,
                focal: false,
                focal_35mm: true,
            }),
            percent: false,
            year: None,
            camera: None,
            lens: None,
            no_cache: false,
        },
        false,
    );
    assert!(!photos_35.show_by_year());
    assert!(!photos_35.show_focal_dist());
    assert!(photos_35.show_focal_35mm());
}


#[test]
fn stats_json_handles_plain_vs_extended_rounding_and_empty_report() {
    let report = StatsReport {
        total_assets: 3,
        total_contents: 400_960,
        total_present_files: 6,
        total_present_bytes: 1_000,
        backed_up_contents: 400_959,
        backed_up_2plus_domains: 0,
        by_backup_domain: vec![],
        by_format: vec![BucketCount {
            label: "CR3".into(),
            count: 2,
            total_bytes: 333,
        }],
        by_camera: vec![BucketCount {
            label: "Canon EOS R5".into(),
            count: 3,
            total_bytes: 0,
        }],
        by_lens: vec![BucketCount {
            label: "RF50mm".into(),
            count: 3,
            total_bytes: 0,
        }],
        by_storage: vec![],
    };
    let mut stats_cfg = StatsConfig {
        currency: "   ".into(),
        ..Default::default()
    };
    stats_cfg.camera_prices.insert("Canon EOS R5".into(), 1000.0);

    // 1. Default summary request emits plain StatsReport (no extended-only keys)
    let plain_req = StatsRequest::default();
    let plain_val = json::build_stats_json_value(&json::StatsJsonPayload {
        report: &report,
        by_year: None,
        gear_history: None,
        focal_dist: None,
        coverage: None,
        timeline_svg_path: None,
        coverage_svg_path: None,
        stats_cfg: &stats_cfg,
        req: &plain_req,
    })
    .unwrap();
    assert!(plain_val.get("backed_up_percent").is_none());
    assert!(plain_val.get("currency").is_none());
    assert_eq!(plain_val["total_assets"], 3);

    // 2. Extended JSON with percent, cost, split_extenders, and rounding
    let ext_req = StatsRequest {
        common: StatsCommonOpts {
            show_percent: true,
            ..Default::default()
        },
        category: StatsCategory::Gear(GearStatsRequest {
            show_gear_history: true,
            show_cost_per_shot: true,
            split_extenders: true,
            ..Default::default()
        }),
    };
    let years = vec![YearStatsRow {
        year: "2025".into(),
        assets: 2,
        active_days: 2,
        top_camera: Some("Canon EOS R5".into()),
        top_lens: Some("RF50mm".into()),
    }];
    let gh = GearHistoryReport {
        cameras: vec![GearTimelineRow {
            name: "Canon EOS R5".into(),
            assets: 3,
            active_days: 2,
            first_captured: Some("2025-01-01".into()),
            last_captured: Some("2025-01-02".into()),
            top_partner: Some("RF50mm".into()),
        }],
        lenses: vec![],
    };
    let ext_val = json::build_stats_json_value(&json::StatsJsonPayload {
        report: &report,
        by_year: Some(&years),
        gear_history: Some(&gh),
        focal_dist: None,
        coverage: None,
        timeline_svg_path: Some("out/timeline.svg"),
        coverage_svg_path: None,
        stats_cfg: &stats_cfg,
        req: &ext_req,
    })
    .unwrap();
    // 400_959 / 400_960 must never round up to 100.0
    assert_eq!(ext_val["backed_up_percent"], 99.99);
    assert_eq!(ext_val["currency"], "JPY");
    assert_eq!(ext_val["split_extenders"], true);
    assert_eq!(ext_val["by_format"][0]["count_percent"], 33.33);
    assert_eq!(ext_val["by_format"][0]["bytes_percent"], 33.3);
    assert_eq!(ext_val["by_camera"][0]["percent"], 100.0);
    assert_eq!(ext_val["by_camera"][0]["cost_per_shot"], 333.33);
    assert_eq!(ext_val["by_year"][0]["percent"], 66.67);
    assert_eq!(ext_val["gear_history"]["cameras"][0]["cost_per_shot"], 333.33);
    assert_eq!(ext_val["timeline_svg_path"], "out/timeline.svg");

    // 3. Empty report with percent & cost produces finite 0.0 percentages without NaN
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
    let empty_val = json::build_stats_json_value(&json::StatsJsonPayload {
        report: &empty,
        by_year: None,
        gear_history: None,
        focal_dist: None,
        coverage: None,
        timeline_svg_path: None,
        coverage_svg_path: None,
        stats_cfg: &stats_cfg,
        req: &ext_req,
    })
    .unwrap();
    assert_eq!(empty_val["backed_up_percent"], 0.0);
    assert_eq!(empty_val["by_camera"].as_array().unwrap().len(), 0);
}

#[test]
fn stats_coverage_text_and_svg_inputs_match_metrics_and_empty_state() {
    let cov = StorageCoverageReport {
        total_contents: 10,
        total_bytes: 10_000,
        backed_up_contents: 8,
        backed_up_bytes: 8_000,
        backed_up_2plus_contents: 5,
        unbacked_contents: 2,
        unbacked_bytes: 2_000,
        local_overlap_contents: 3,
        local_overlap_bytes: 3_000,
        storages: vec![StorageCoverageStorage {
            storage_id: "hot".into(),
            tier: "hot".into(),
            media_type: "nvme".into(),
            priority: 10,
            is_backup: false,
            failure_domain: "local".into(),
            present_contents: 10,
            total_bytes: 10_000,
        }],
        segments: vec![
            StorageCoverageSegment {
                storage_ids: vec!["hot".into()],
                content_count: 2,
                total_bytes: 2_000,
                has_backup: false,
                backup_domains: 0,
                local_copy_count: 1,
            },
            StorageCoverageSegment {
                storage_ids: vec!["hot".into(), "warm".into(), "bak1".into(), "bak2".into()],
                content_count: 3,
                total_bytes: 3_000,
                has_backup: true,
                backup_domains: 2,
                local_copy_count: 2,
            },
        ],
    };
    let cov_text = text::format_coverage_text(&cov);
    assert!(cov_text.contains("Storage Coverage & Overlap Matrix:"));
    assert!(cov_text.contains("[UNBACKED     ]"));
    assert!(cov_text.contains("20.0%"));
    assert!(cov_text.contains("[3-2-1+OVERLAP]"));
    assert!(cov_text.contains("30.0%"));
    assert!(cov_text.contains("hot + warm + bak1 + bak2"));

    let empty_cov = StorageCoverageReport {
        total_contents: 0,
        total_bytes: 0,
        backed_up_contents: 0,
        backed_up_bytes: 0,
        backed_up_2plus_contents: 0,
        unbacked_contents: 0,
        unbacked_bytes: 0,
        local_overlap_contents: 0,
        local_overlap_bytes: 0,
        storages: vec![],
        segments: vec![],
    };
    let empty_cov_text = text::format_coverage_text(&empty_cov);
    assert!(empty_cov_text.contains("Total: 0 contents"));

    let svg_in = svg::build_coverage_svg_input(&cov, true);
    assert!(matches!(svg_in.metric, CoverageSvgMetric::Bytes));
    let cov_svg = render_coverage_svg(&svg_in);
    assert!(cov_svg.contains("<svg"));
    assert!(cov_svg.contains("</svg>"));
    assert!(cov_svg.contains("Storage Coverage"));
    assert!(cov_svg.contains("hot"));

    // Timeline SVG input filtering: min_shots, exclude_camera, split_extenders, empty years
    let report = StatsReport {
        total_assets: 150,
        total_contents: 150,
        total_present_files: 150,
        total_present_bytes: 1_500_000,
        backed_up_contents: 150,
        backed_up_2plus_domains: 0,
        by_backup_domain: vec![],
        by_format: vec![],
        by_camera: vec![],
        by_lens: vec![],
        by_storage: vec![],
    };
    let gh = GearHistoryReport {
        cameras: vec![
            GearTimelineRow {
                name: "Canon EOS R5".into(),
                assets: 120,
                active_days: 10,
                first_captured: Some("2024-01-01".into()),
                last_captured: Some("2025-12-31".into()),
                top_partner: None,
            },
            GearTimelineRow {
                name: "iPhone 15 Pro".into(),
                assets: 120,
                active_days: 5,
                first_captured: Some("2025-01-01".into()),
                last_captured: Some("2025-02-01".into()),
                top_partner: None,
            },
            GearTimelineRow {
                name: "Rare Camera".into(),
                assets: 10,
                active_days: 1,
                first_captured: Some("2025-01-01".into()),
                last_captured: Some("2025-01-01".into()),
                top_partner: None,
            },
        ],
        lenses: vec![
            GearTimelineRow {
                name: "RF100-500mm".into(),
                assets: 100,
                active_days: 10,
                first_captured: Some("2024-01-01".into()),
                last_captured: Some("2025-12-31".into()),
                top_partner: None,
            },
            GearTimelineRow {
                name: "Extender RF1.4x".into(),
                assets: 80,
                active_days: 8,
                first_captured: Some("2024-06-01".into()),
                last_captured: Some("2025-12-31".into()),
                top_partner: None,
            },
        ],
    };
    let req = StatsRequest {
        common: StatsCommonOpts::default(),
        category: StatsCategory::Gear(GearStatsRequest {
            split_extenders: true,
            min_shots: 50,
            exclude_camera: vec!["iphone".into()],
            ..Default::default()
        }),
    };
    let years = vec![
        YearStatsRow {
            year: "2024".into(),
            assets: 70,
            active_days: 5,
            top_camera: None,
            top_lens: None,
        },
        YearStatsRow {
            year: "2025".into(),
            assets: 80,
            active_days: 5,
            top_camera: None,
            top_lens: None,
        },
    ];
    let tl_in = svg::build_timeline_svg_input(&report, &gh, &years, &req);
    assert_eq!(tl_in.title, "Camera & Lens History (2024 - 2025)");
    assert_eq!(tl_in.cameras.len(), 1);
    assert_eq!(tl_in.cameras[0].name, "Canon EOS R5");
    assert_eq!(tl_in.lenses.len(), 1);
    assert_eq!(tl_in.extenders.len(), 1);
    assert_eq!(tl_in.extenders[0].name, "Extender RF1.4x");
    let tl_svg = render_timeline_svg(&tl_in);
    assert!(tl_svg.contains("<svg"));
    assert!(tl_svg.contains("</svg>"));
    assert!(tl_svg.contains("Canon EOS R5"));
    assert!(tl_svg.contains("Extender RF1.4x"));

    // Empty annual rows fall back to title without year range
    let empty_tl_in = svg::build_timeline_svg_input(&report, &gh, &[], &req);
    assert_eq!(empty_tl_in.title, "Camera & Lens History");
}
