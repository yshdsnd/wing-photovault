use super::*;
use std::cell::Cell;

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
