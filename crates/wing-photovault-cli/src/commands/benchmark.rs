use crate::cli::*;
use crate::common::*;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::Result;
use rayon::prelude::*;
use serde::Serialize;
use wing_photovault_core::config::{ExifBackend, StorageConfig};
use wing_photovault_core::hashing::hash_file;
use wing_photovault_core::metadata::{
    extract_native, MetadataSession,
};
use wing_photovault_core::model::{
    AccessMode, BackupMode, HashAlgorithm,
    MediaType, StorageTier,
};
use wing_photovault_core::scanner::discover_storage_files;
use wing_photovault_db::{
    Database, FindCursor, FindFilter,
};

pub(crate) fn cmd_benchmark(
    config_path: &Path,
    target_path: &Path,
    limit: usize,
    with_exiftool: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let allowed_exts = cfg.normalized_extensions();

    let tmp_storage = StorageConfig {
        id: "benchmark".into(),
        root: target_path.to_path_buf(),
        media: MediaType::Nvme,
        tier: StorageTier::Hot,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        io_group: None,
        exclude_paths: Vec::new(),
        remote_scan: None,
    };

    let t0 = Instant::now();
    let mut discovery = discover_storage_files(&tmp_storage, &allowed_exts, false);
    let discover_secs = t0.elapsed().as_secs_f64();
    if discovery.files.len() > limit {
        discovery.files.truncate(limit);
    }

    let file_count = discovery.files.len();
    let total_bytes: u64 = discovery.files.iter().map(|f| f.byte_size).sum();

    let t_b3 = Instant::now();
    let b3_ok = discovery
        .files
        .par_iter()
        .filter(|f| hash_file(&f.abs_path, HashAlgorithm::Blake3, true).is_ok())
        .count();
    let b3_secs = t_b3.elapsed().as_secs_f64().max(1e-9);

    let t_s256 = Instant::now();
    let s256_ok = discovery
        .files
        .par_iter()
        .filter(|f| hash_file(&f.abs_path, HashAlgorithm::Sha256, true).is_ok())
        .count();
    let s256_secs = t_s256.elapsed().as_secs_f64().max(1e-9);

    let t_exif = Instant::now();
    let native_exif_ok = discovery
        .files
        .par_iter()
        .filter(|f| extract_native(&f.abs_path, &f.ext).is_some())
        .count();
    let native_exif_secs = t_exif.elapsed().as_secs_f64().max(1e-9);

    let (exiftool_ok, exiftool_secs) = if with_exiftool || cfg.exif.backend == ExifBackend::ExifTool
    {
        let session = MetadataSession::new(cfg.exif.clone());
        let t = Instant::now();
        let ok = discovery
            .files
            .iter()
            .filter(|f| session.extract_via_exiftool(&f.abs_path).is_some())
            .count();
        (Some(ok), Some(t.elapsed().as_secs_f64().max(1e-9)))
    } else {
        (None, None)
    };

    #[derive(Serialize)]
    struct BenchReport {
        path: String,
        files_tested: usize,
        total_bytes: u64,
        discover_secs: f64,
        blake3_secs: f64,
        blake3_mb_per_sec: f64,
        blake3_ok: usize,
        sha256_secs: f64,
        sha256_mb_per_sec: f64,
        sha256_ok: usize,
        native_exif_secs: f64,
        native_exif_files_per_sec: f64,
        native_exif_ok: usize,
        exiftool_secs: Option<f64>,
        exiftool_ok: Option<usize>,
    }

    let mb = total_bytes as f64 / (1000.0 * 1000.0);
    let report = BenchReport {
        path: target_path.to_string_lossy().into_owned(),
        files_tested: file_count,
        total_bytes,
        discover_secs,
        blake3_secs: b3_secs,
        blake3_mb_per_sec: mb / b3_secs,
        blake3_ok: b3_ok,
        sha256_secs: s256_secs,
        sha256_mb_per_sec: mb / s256_secs,
        sha256_ok: s256_ok,
        native_exif_secs,
        native_exif_files_per_sec: file_count as f64 / native_exif_secs,
        native_exif_ok,
        exiftool_secs,
        exiftool_ok,
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            crate::common::print_json(&report)?;
        }
        OutputFormat::Text => {
            println!("Benchmark target : {}", report.path);
            println!(
                "Files tested     : {} ({})",
                report.files_tested,
                human_bytes(report.total_bytes)
            );
            println!("Discovery        : {:.3}s", report.discover_secs);
            println!(
                "BLAKE3           : {:.3}s ({:.1} MB/s, ok={})",
                report.blake3_secs, report.blake3_mb_per_sec, report.blake3_ok
            );
            println!(
                "SHA-256          : {:.3}s ({:.1} MB/s, ok={})",
                report.sha256_secs, report.sha256_mb_per_sec, report.sha256_ok
            );
            println!(
                "Native EXIF      : {:.3}s ({:.1} files/s, parsed={}/{})",
                report.native_exif_secs,
                report.native_exif_files_per_sec,
                report.native_exif_ok,
                report.files_tested
            );
            if let (Some(secs), Some(ok)) = (report.exiftool_secs, report.exiftool_ok) {
                println!(
                    "ExifTool (CLI)   : {:.3}s ({:.1} files/s, parsed={}/{})",
                    secs,
                    report.files_tested as f64 / secs,
                    ok,
                    report.files_tested
                );
            }
        }
    }

    Ok(())
}

pub(crate) fn cmd_benchmark_db_scale(target_files: usize, format: OutputFormat) -> Result<()> {
    if target_files == 0 {
        anyhow::bail!("--db-scale must be at least 1");
    }

    struct TempBenchDir(PathBuf);
    impl Drop for TempBenchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = TempBenchDir(
        std::env::temp_dir().join(format!("wingpv-db-bench-{}-{stamp}", std::process::id())),
    );
    std::fs::create_dir_all(&tmp_dir.0)?;
    let db_path = tmp_dir.0.join("synthetic-bench.db");

    let mut db = Database::create_new(&db_path)?;

    let t_seed = Instant::now();
    let seeded = db.seed_synthetic_benchmark(target_files)?;
    let seed_secs = t_seed.elapsed().as_secs_f64().max(1e-9);

    let db_size_bytes = ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| {
            let p = PathBuf::from(format!("{}{suffix}", db_path.display()));
            std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
        })
        .sum::<u64>();

    let t_status = Instant::now();
    let st = db.status()?;
    let status_ms = t_status.elapsed().as_secs_f64() * 1000.0;

    let t_stats = Instant::now();
    let _stats = db.stats()?;
    let stats_ms = t_stats.elapsed().as_secs_f64() * 1000.0;

    let t_year = Instant::now();
    let _yearly = db.stats_by_year()?;
    let stats_by_year_ms = t_year.elapsed().as_secs_f64() * 1000.0;

    let t_gh = Instant::now();
    let _gh = db.gear_history()?;
    let gear_history_ms = t_gh.elapsed().as_secs_f64() * 1000.0;

    let t_p1 = Instant::now();
    let page1 = db.find_page(&FindFilter {
        limit: Some(100),
        ..Default::default()
    })?;
    let find_first_page_ms = t_p1.elapsed().as_secs_f64() * 1000.0;

    let (find_next_page_ms, find_next_page_rows) = if let Some(raw_cur) = &page1.next_cursor {
        let cur = FindCursor::decode(raw_cur).map_err(|e| anyhow::anyhow!(e))?;
        let t_p2 = Instant::now();
        let page2 = db.find_page(&FindFilter {
            limit: Some(100),
            cursor: Some(cur),
            ..Default::default()
        })?;
        (t_p2.elapsed().as_secs_f64() * 1000.0, page2.items.len())
    } else {
        (0.0, 0)
    };

    let t_filt = Instant::now();
    let filtered = db.find_page(&FindFilter {
        camera: Some("R5m2".to_string()),
        lens: Some("RF100-500".to_string()),
        limit: Some(100),
        ..Default::default()
    })?;
    let find_filtered_ms = t_filt.elapsed().as_secs_f64() * 1000.0;

    let mut aliases = std::collections::HashMap::new();
    aliases.insert(
        "Unknown 100-400mm".to_string(),
        "EF100-400mm f/4.5-5.6L IS USM".to_string(),
    );
    aliases.insert(
        "Unknown 28-75mm".to_string(),
        "TAMRON SP AF 28-75mm F/2.8 XR Di".to_string(),
    );

    let t_nd = Instant::now();
    let _norm_dry = db.reapply_lens_aliases(&aliases, true)?;
    let normalize_lenses_dry_run_ms = t_nd.elapsed().as_secs_f64() * 1000.0;

    let t_na = Instant::now();
    let norm_apply = db.reapply_lens_aliases(&aliases, false)?;
    let normalize_lenses_apply_ms = t_na.elapsed().as_secs_f64() * 1000.0;

    // Close DB before dropping TempBenchDir (important on Windows file locks)
    drop(db);

    #[derive(Serialize)]
    struct DbScaleBenchReport {
        files_created: u64,
        assets_created: u64,
        contents_created: u64,
        present_files_verified: i64,
        db_size_bytes: u64,
        bytes_per_file: u64,
        seed_secs: f64,
        seed_files_per_sec: f64,
        status_ms: f64,
        stats_ms: f64,
        stats_by_year_ms: f64,
        gear_history_ms: f64,
        find_first_page_ms: f64,
        find_first_page_rows: usize,
        find_next_page_ms: f64,
        find_next_page_rows: usize,
        find_filtered_ms: f64,
        find_filtered_rows: usize,
        normalize_lenses_dry_run_ms: f64,
        normalize_lenses_apply_ms: f64,
        normalize_lenses_applied_assets: u64,
    }

    let report = DbScaleBenchReport {
        files_created: seeded.files_created,
        assets_created: seeded.assets_created,
        contents_created: seeded.contents_created,
        present_files_verified: st.total_present_files,
        db_size_bytes,
        bytes_per_file: db_size_bytes / seeded.files_created.max(1),
        seed_secs,
        seed_files_per_sec: seeded.files_created as f64 / seed_secs,
        status_ms,
        stats_ms,
        stats_by_year_ms,
        gear_history_ms,
        find_first_page_ms,
        find_first_page_rows: page1.items.len(),
        find_next_page_ms,
        find_next_page_rows,
        find_filtered_ms,
        find_filtered_rows: filtered.items.len(),
        normalize_lenses_dry_run_ms,
        normalize_lenses_apply_ms,
        normalize_lenses_applied_assets: norm_apply.assets_updated,
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            crate::common::print_json(&report)?;
        }
        OutputFormat::Text => {
            println!("DB Scale Benchmark (temporary synthetic SQLite WAL DB):");
            println!(
                "  Records            : {} files / {} assets / {} contents",
                report.files_created, report.assets_created, report.contents_created
            );
            println!(
                "  DB size (incl WAL) : {} ({} B/file)",
                human_bytes(report.db_size_bytes),
                report.bytes_per_file
            );
            println!(
                "  Seed throughput    : {:.3}s ({:.0} files/s)",
                report.seed_secs, report.seed_files_per_sec
            );
            println!("  status()           : {:.2} ms", report.status_ms);
            println!("  stats()            : {:.2} ms", report.stats_ms);
            println!("  stats_by_year()    : {:.2} ms", report.stats_by_year_ms);
            println!("  gear_history()     : {:.2} ms", report.gear_history_ms);
            println!(
                "  find page 1 (100)  : {:.2} ms ({} rows)",
                report.find_first_page_ms, report.find_first_page_rows
            );
            println!(
                "  find page 2 cursor : {:.2} ms ({} rows)",
                report.find_next_page_ms, report.find_next_page_rows
            );
            println!(
                "  find filtered      : {:.2} ms ({} rows)",
                report.find_filtered_ms, report.find_filtered_rows
            );
            println!(
                "  normalize dry-run  : {:.2} ms",
                report.normalize_lenses_dry_run_ms
            );
            println!(
                "  normalize apply    : {:.2} ms ({} assets updated)",
                report.normalize_lenses_apply_ms, report.normalize_lenses_applied_assets
            );
        }
    }

    Ok(())
}


