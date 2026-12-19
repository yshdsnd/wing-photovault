use crate::cli::*;
use crate::common::*;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Serialize;
use tracing::warn;
use wing_photovault_core::config::Config;
use wing_photovault_core::manifest_emit::{
    emit_manifest_jsonl, validate_emit_root, EmitManifestOptions,
};
use wing_photovault_core::metadata::apply_lens_aliases;
use wing_photovault_core::model::{
    current_host_os, is_sidecar_extension, FileRole, ScanManifestRecord, StorageStatus,
};
use wing_photovault_db::{
    Database, ScanRunSummary, UpsertFileInput,
};

pub(crate) fn cmd_export_manifest(
    config_path: &Path,
    storage_id: &str,
    output_path: Option<&Path>,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let db = Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id);

    let exported = match output_path {
        Some(path) => {
            let file = File::create_new(path)
                .with_context(|| format!("failed to create manifest file: {}", path.display()))?;
            let mut writer = BufWriter::new(file);
            let count = db.stream_storage_manifest(storage_id, |rec| {
                let line = serde_json::to_string(&rec).map_err(io::Error::other)?;
                writeln!(writer, "{line}")
            })?;
            writer.flush()?;
            count
        }
        None => {
            let stdout = io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            let _count = db.stream_storage_manifest(storage_id, |rec| {
                let line = serde_json::to_string(&rec).map_err(io::Error::other)?;
                writeln!(writer, "{line}")
            })?;
            writer.flush()?;
            return Ok(());
        }
    };

    #[derive(Serialize)]
    struct ExportSummary {
        storage_id: String,
        output_path: String,
        records_exported: u64,
    }

    let summary = ExportSummary {
        storage_id: storage_id.to_string(),
        output_path: output_path
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        records_exported: exported,
    };

    match format {
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&summary)?),
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::Text => {
            println!(
                "Exported {} records for storage '{}' -> {}",
                summary.records_exported, summary.storage_id, summary.output_path
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_emit_manifest(
    config_path: &Path,
    source: &Path,
    storage_id: &str,
    output_path: Option<&Path>,
    hash_override: Option<&str>,
    native_exif: bool,
    cooldown_every: usize,
    cooldown_secs: u64,
    max_files: Option<usize>,
    state_cache: Option<PathBuf>,
    changed_since: Option<&str>,
    exclude_paths: Vec<String>,
    format: OutputFormat,
) -> Result<()> {
    validate_emit_root(source).map_err(|e| anyhow::anyhow!(e))?;
    let changed_since_ns = match changed_since {
        Some(raw) => Some(
            wing_photovault_core::manifest_emit::parse_changed_since_ns(raw)
                .map_err(|e| anyhow::anyhow!(e))?,
        ),
        None => None,
    };
    let cfg = load_config_or_default(config_path)?;
    let hash_algo = match hash_override {
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "blake3" => wing_photovault_core::model::HashAlgorithm::Blake3,
            "sha256" => wing_photovault_core::model::HashAlgorithm::Sha256,
            other => anyhow::bail!(
                "unsupported `--hash` algorithm '{other}' (expected `blake3` or `sha256`)"
            ),
        },
        None => cfg.hash.algorithm,
    };
    let opts = EmitManifestOptions {
        storage_id: storage_id.to_string(),
        root: source.to_path_buf(),
        hash_algo,
        partial_hash: cfg.hash.partial_hash_enabled,
        native_exif,
        follow_symlinks: cfg.scan.follow_symlinks,
        exclude_paths: exclude_paths
            .into_iter()
            .map(|raw| {
                let p = PathBuf::from(&raw);
                if p.is_absolute() {
                    p
                } else {
                    source.join(p)
                }
            })
            .collect(),
        cooldown_every,
        cooldown_secs,
        max_files,
        allowed_exts: Some(cfg.normalized_extensions()),
        state_cache,
        changed_since_ns,
    };

    let mut last_report = Instant::now();
    let summary = match output_path {
        Some(path) => {
            let file = File::create_new(path)
                .with_context(|| format!("failed to create manifest file: {}", path.display()))?;
            let mut writer = BufWriter::new(file);
            emit_manifest_jsonl(&opts, &mut writer, |p| {
                if (p.emitted > 0 && p.emitted.is_multiple_of(1000))
                    || last_report.elapsed() >= Duration::from_secs(5)
                {
                    eprintln!(
                        "scanned={} emitted={} skipped={} ({})",
                        p.scanned,
                        p.emitted,
                        p.skipped,
                        human_bytes(p.bytes_hashed)
                    );
                    last_report = Instant::now();
                }
            })?
        }
        None => {
            let stdout = io::stdout();
            let mut writer = BufWriter::new(stdout.lock());
            let result = emit_manifest_jsonl(&opts, &mut writer, |_| {})?;
            anyhow::ensure!(result.errors == 0, "manifest incomplete");
            return Ok(());
        }
    };

    match format {
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&summary)?),
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::Text => {
            println!(
                "Emitted {} records ({}, errors={}, {:.2}s) for '{}' -> {}",
                summary.files_emitted,
                human_bytes(summary.bytes_hashed),
                summary.errors,
                summary.elapsed_ms as f64 / 1000.0,
                summary.storage_id,
                output_path
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
        }
    }
    anyhow::ensure!(summary.errors == 0, "manifest incomplete");
    Ok(())
}

pub(crate) fn cmd_import_manifest(
    config_path: &Path,
    input_path: &Path,
    storage_override: Option<&str>,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    let db = Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id);
    db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;

    let (mut reader, total_bytes): (Box<dyn BufRead>, u64) = if input_path == Path::new("-") {
        (Box::new(BufReader::new(io::stdin())), 0)
    } else {
        let file = File::open(input_path)
            .with_context(|| format!("failed to open manifest file: {}", input_path.display()))?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        (Box::new(BufReader::new(file)), len)
    };
    let batch_size = cfg.performance.db_batch_size.max(1);

    let pb = if quiet || total_bytes == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total_bytes), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] [{bar:24.cyan/blue}] {bytes}/{total_bytes} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar())
            .progress_chars("=> "),
        );
        p
    };
    let started = Instant::now();
    let mut bytes_read: u64 = 0;

    let mut line = String::new();
    let mut line_no: u64 = 0;
    let mut total_read: u64 = 0;
    let mut total_added: u64 = 0;
    let mut total_updated: u64 = 0;
    let mut total_rejected: u64 = 0;
    let mut batches: std::collections::HashMap<String, Vec<UpsertFileInput>> =
        std::collections::HashMap::new();
    let mut scan_runs: std::collections::HashMap<String, i64> = std::collections::HashMap::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        bytes_read += n as u64;
        line_no += 1;
        if line.len() > MAX_LINE_BYTES {
            warn!(line_no, "manifest line exceeds size limit; rejecting");
            total_rejected += 1;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let mut rec: ScanManifestRecord = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                warn!(line_no, error = %err, "failed to parse manifest JSONL line");
                total_rejected += 1;
                continue;
            }
        };
        if let Some(override_id) = storage_override {
            rec.storage_id = override_id.to_string();
        }
        if let Err(reason) = rec.validate() {
            warn!(line_no, reason = %reason, "rejected invalid manifest record");
            total_rejected += 1;
            continue;
        }
        if let Some(meta) = rec.metadata.as_mut() {
            apply_lens_aliases(meta, &cfg.exif.lens_aliases);
        }

        let Some(storage_cfg) = cfg.storages.iter().find(|s| s.id == rec.storage_id) else {
            anyhow::bail!(
                "manifest references storage_id '{}' which is not configured in {} (use --storage to map it)",
                rec.storage_id,
                config_path.display()
            );
        };

        let run_id = if let Some(&rid) = scan_runs.get(&storage_cfg.id) {
            rid
        } else {
            let status = if storage_cfg.root.exists() {
                StorageStatus::Online
            } else {
                StorageStatus::Offline
            };
            db.upsert_storage(storage_cfg, &cfg.host.id, status)?;
            let rid = db.start_scan_run(&storage_cfg.id, "manifest-import")?;
            scan_runs.insert(storage_cfg.id.clone(), rid);
            rid
        };

        let file_role = if is_sidecar_extension(&rec.ext) {
            FileRole::Sidecar
        } else {
            storage_cfg.tier.default_file_role()
        };
        let input = UpsertFileInput {
            storage_id: storage_cfg.id.clone(),
            rel_path: rec.rel_path,
            file_name: rec.file_name,
            file_stem: rec.file_stem,
            ext: rec.ext,
            byte_size: rec.byte_size,
            mtime_ns: rec.mtime_ns,
            ctime_ns: rec.ctime_ns,
            media_kind: rec.media_kind,
            format: rec.format,
            role: file_role,
            hash_algo: rec.hash_algo,
            hash_hex: rec.hash_hex,
            partial_hash: rec.partial_hash,
            metadata: rec.metadata,
        };
        total_read += 1;

        let entry = batches.entry(storage_cfg.id.clone()).or_default();
        entry.push(input);
        if entry.len() >= batch_size {
            let to_flush = std::mem::take(entry);
            let report = db.upsert_scanned_batch(&to_flush, run_id)?;
            total_added += report.added;
            total_updated += report.updated;
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let rate = (total_read as f64 / elapsed) as u64;
            pb.set_position(bytes_read.min(total_bytes));
            pb.set_message(format!(
                "{total_read} recs (add={total_added} upd={total_updated} {rate}/s)"
            ));
        } else if line_no.is_multiple_of(512) {
            pb.set_position(bytes_read.min(total_bytes));
        }
    }

    pb.set_position(total_bytes);
    let mut total_paired: u64 = 0;
    for (storage_id, items) in batches {
        let run_id = *scan_runs.get(&storage_id).unwrap();
        if !items.is_empty() {
            let report = db.upsert_scanned_batch(&items, run_id)?;
            total_added += report.added;
            total_updated += report.updated;
        }
        pb.set_message(format!(
            "pairing RAW+JPEG & sidecars for [{storage_id}] ({total_read} recs)..."
        ));
        let pair_rep = db.pair_raw_jpeg_assets(&storage_id)?;
        let _ = db.link_sidecar_files(&storage_id)?;
        total_paired += pair_rep.pairs_merged;

        let summary = ScanRunSummary {
            scan_run_id: run_id,
            storage_id: storage_id.clone(),
            mode: "manifest-import".to_string(),
            status: "completed".to_string(),
            files_scanned: total_read,
            files_added: total_added,
            files_updated: total_updated,
            raw_jpeg_merged: pair_rep.pairs_merged,
            error_count: total_rejected,
            ..Default::default()
        };
        db.finish_scan_run(&summary, None)?;
    }
    pb.finish_and_clear();
    if total_added + total_updated > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    #[derive(Serialize)]
    struct ImportSummary {
        input_path: String,
        records_read: u64,
        files_added: u64,
        files_updated: u64,
        raw_jpeg_merged: u64,
        records_rejected: u64,
    }

    let summary = ImportSummary {
        input_path: input_path.to_string_lossy().into_owned(),
        records_read: total_read,
        files_added: total_added,
        files_updated: total_updated,
        raw_jpeg_merged: total_paired,
        records_rejected: total_rejected,
    };

    match format {
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&summary)?),
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        OutputFormat::Text => {
            println!(
                "Imported manifest {}: read={} added={} updated={} paired={} rejected={}",
                summary.input_path,
                summary.records_read,
                summary.files_added,
                summary.files_updated,
                summary.raw_jpeg_merged,
                summary.records_rejected
            );
        }
    }
    if summary.records_rejected > 0 {
        anyhow::bail!(
            "manifest import rejected {} invalid/malformed line(s) ({} valid record(s) imported; see stderr warnings)",
            summary.records_rejected,
            summary.records_read
        );
    }
    Ok(())
}
