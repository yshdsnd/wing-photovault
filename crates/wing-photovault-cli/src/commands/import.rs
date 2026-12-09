use crate::cli::*;
use crate::common::*;
use crate::ux;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus,
    VerifiedCopyResult,
};
use wing_photovault_core::hashing::{hash_file, partial_hash_file};
use wing_photovault_core::ingest::{
    build_ingest_rel_path_with_camera_dir, extract_camera_subdir, sanitize_subdir_suffix,
    IngestDateLayout,
};
use wing_photovault_core::metadata::MetadataSession;
use wing_photovault_core::model::{
    current_host_os, is_sidecar_extension, AccessMode, BackupMode, FileRole,
    MediaType, StorageStatus, StorageTier,
};
use wing_photovault_core::scanner::{discover_storage_files, DiscoveredFile};
use wing_photovault_core::volume::{verify_volume_identity, VolumeCheck};
use wing_photovault_db::{
    Database, JournalEntryInput, ScanRunSummary, UpsertFileInput,
};

pub(crate) struct IngestOpts<'a> {
    pub(crate) source: &'a Path,
    pub(crate) dst_storage_id: &'a str,
    pub(crate) date_layout_raw: &'a str,
    pub(crate) subdir: Option<&'a str>,
    pub(crate) preserve_camera_dir: bool,
    pub(crate) include_sidecars: bool,
    pub(crate) workers_override: Option<usize>,
    pub(crate) dry_run: bool,
    pub(crate) quiet: bool,
    pub(crate) emit_output: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct IngestItemResult {
    pub(crate) src_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dst_rel_path: Option<String>,
    pub(crate) byte_size: u64,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct IngestReport {
    pub(crate) dry_run: bool,
    pub(crate) source: String,
    pub(crate) dst_storage_id: String,
    pub(crate) discovered: u64,
    pub(crate) copied: u64,
    pub(crate) would_copy: u64,
    pub(crate) skipped_in_catalog: u64,
    pub(crate) skipped_identical: u64,
    pub(crate) conflicts: u64,
    pub(crate) errors: u64,
    pub(crate) bytes_copied: u64,
    pub(crate) raw_jpeg_merged: u64,
    pub(crate) sidecars_linked: u64,
    pub(crate) elapsed_ms: u128,
    pub(crate) items: Vec<IngestItemResult>,
}

pub(crate) fn cmd_ingest(
    config_path: &Path,
    opts: IngestOpts<'_>,
    format: OutputFormat,
) -> Result<IngestReport> {
    let started = Instant::now();
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    let layout = IngestDateLayout::parse(opts.date_layout_raw)
        .map_err(|msg| anyhow::anyhow!(msg))?;
    let subdir_clean = match opts.subdir {
        Some(raw) => {
            let s = sanitize_subdir_suffix(raw).map_err(|msg| anyhow::anyhow!(msg))?;
            if s.is_empty() { None } else { Some(s) }
        }
        None => None,
    };

    if !opts.source.is_dir() {
        anyhow::bail!("import source directory does not exist: {}", opts.source.display());
    }

    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == opts.dst_storage_id) else {
        anyhow::bail!(
            "destination storage '{}' is not configured in {}",
            opts.dst_storage_id,
            config_path.display()
        );
    };

    // Fail Closed: never ingest into read_only, backup tier, or external backup storages.
    if !dst_storage.allows_mutation() || dst_storage.tier == StorageTier::Backup {
        anyhow::bail!(
            "refusing to import into storage '{}' (tier={}, access_mode={}, backup_mode={}): destination must be a writable non-backup storage",
            dst_storage.id,
            dst_storage.tier,
            dst_storage.access_mode,
            dst_storage.backup_mode
        );
    }
    if !dst_storage.root.is_dir() {
        anyhow::bail!(
            "destination storage '{}' root is offline/inaccessible: {}",
            dst_storage.id,
            dst_storage.root.display()
        );
    }

    let mut db = if opts.dry_run {
        if !cfg.general.db_path.exists() {
            anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
        }
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    // Enforce volume_id identity on destination storage if configured/recorded
    let expected_vid = dst_storage
        .volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&dst_storage.id).ok().flatten());
    match verify_volume_identity(&dst_storage.root, expected_vid.as_deref()) {
        VolumeCheck::Matched(_) | VolumeCheck::Unconstrained { .. } => {}
        VolumeCheck::MissingMarker { expected } => {
            anyhow::bail!(
                "destination storage '{}' is missing .wing-volume-id marker (expected '{}'); refusing import (Fail Closed)",
                dst_storage.id,
                expected
            );
        }
        VolumeCheck::Mismatch { expected, found } => {
            anyhow::bail!(
                "destination storage '{}' has wrong volume mounted (expected '{}', found '{}'); refusing import (Fail Closed)",
                dst_storage.id,
                expected,
                found
            );
        }
    }

    // Ensure destination storage row exists in DB before inserting journal entries (FK constraint)
    if !opts.dry_run {
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
    }

    // Build read-only ephemeral walker config (NEVER registered in `storages` table!)
    let card_walker_cfg = StorageConfig {
        id: "__ephemeral_ingest_card__".to_string(),
        root: opts.source.to_path_buf(),
        media: MediaType::Removable,
        tier: StorageTier::Inbox,
        access_mode: AccessMode::ReadOnly,
        backup_mode: BackupMode::None,
        failure_domain: None,
        backup_domain: None,
        sealed: false,
        min_free_gb: None,
        volume_id: None,
        priority: None,
        io_workers: None,
        exclude_paths: Vec::new(),
    };
    let allowed_exts = cfg.normalized_extensions();
    let discovery = discover_storage_files(&card_walker_cfg, &allowed_exts, false);
    let card_files: Vec<DiscoveredFile> = discovery
        .files
        .into_iter()
        .filter(|f| opts.include_sidecars || !is_sidecar_extension(&f.ext))
        .collect();

    let total = card_files.len() as u64;
    let pb = if opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] import {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let meta_session = MetadataSession::new(cfg.exif.clone());
    let op_group_id = format!("ingest-{}", chrono::Utc::now().timestamp_millis());
    let mut report = IngestReport {
        dry_run: opts.dry_run,
        source: opts.source.to_string_lossy().into_owned(),
        dst_storage_id: dst_storage.id.clone(),
        discovered: total,
        copied: 0,
        would_copy: 0,
        skipped_in_catalog: 0,
        skipped_identical: 0,
        conflicts: 0,
        errors: discovery.errors.len() as u64,
        bytes_copied: 0,
        raw_jpeg_merged: 0,
        sidecars_linked: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    let mut seen_hashes_this_run: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut seen_partials_this_run: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut planned_dsts: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut db_sizes = db.load_present_content_sizes()?;

    // Pre-count file sizes on the card so we only read partial/full hashes when a size
    // collision exists either in the DB (`idx_contents_size`) or within the card itself.
    let mut card_size_counts: std::collections::HashMap<u64, usize> =
        std::collections::HashMap::with_capacity(card_files.len());
    for f in &card_files {
        *card_size_counts.entry(f.byte_size).or_insert(0) += 1;
    }

    let source_root_name = opts.source.file_name().and_then(|s| s.to_str());
    let batch_size = cfg.performance.db_batch_size.clamp(1, 256);
    if let Some(0) = opts.workers_override {
        anyhow::bail!("--workers must be >= 1");
    }
    let workers = opts
        .workers_override
        .map(|n| n.clamp(1, 64))
        .unwrap_or_else(|| cfg.performance.workers_for_storage(dst_storage));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("failed to build ingest worker pool")?;

    let scan_run_id = if !opts.dry_run {
        Some(db.start_scan_run(&dst_storage.id, "ingest")?)
    } else {
        None
    };
    let mut added_total = 0u64;
    let mut updated_total = 0u64;

    let bytes_copied_atomic = AtomicU64::new(0);
    let copied_count_atomic = AtomicU64::new(0);
    let skipped_count_atomic = AtomicU64::new(0);

    let update_pb_msg = || {
        let elapsed_s = started.elapsed().as_secs_f64().max(0.001);
        let bytes = bytes_copied_atomic.load(Ordering::Relaxed);
        let mb_per_s = (bytes as f64 / 1_000_000.0) / elapsed_s;
        pb.set_message(format!(
            "copied={} skipped={} ({}, {:.1} MB/s)",
            copied_count_atomic.load(Ordering::Relaxed),
            skipped_count_atomic.load(Ordering::Relaxed),
            human_bytes(bytes),
            mb_per_s,
        ));
    };

    struct PreScanItem {
        file: DiscoveredFile,
        is_sidecar: bool,
        db_size_hit: bool,
        card_size_hit: bool,
        partial_hash: Option<Result<String, String>>,
        meta: Option<wing_photovault_core::model::ExtractedMetadata>,
    }

    struct CopyJob {
        file: DiscoveredFile,
        src_str: String,
        is_sidecar: bool,
        dst_rel_path: String,
        dst_abs: PathBuf,
        pre_hash: Option<wing_photovault_core::hashing::FileHashResult>,
        pre_partial_hash: Option<String>,
        meta: Option<wing_photovault_core::model::ExtractedMetadata>,
    }

    struct CopyJobDone {
        job: CopyJob,
        copy_res: VerifiedCopyResult,
        final_partial_hash: Option<String>,
    }

    let mut remaining = card_files.into_iter();
    loop {
        let chunk: Vec<DiscoveredFile> = remaining.by_ref().take(batch_size).collect();
        if chunk.is_empty() {
            break;
        }

        // Stage 1 (parallel): compute 128 KiB partial hash only for size-collision candidates,
        // and extract lightweight EXIF headers for destination date-folder layout.
        let pre_scanned: Vec<PreScanItem> = pool.install(|| {
            chunk
                .into_par_iter()
                .map(|f| {
                    let is_sidecar = is_sidecar_extension(&f.ext);
                    let db_size_hit = db_sizes.contains(&f.byte_size);
                    let card_size_hit =
                        card_size_counts.get(&f.byte_size).copied().unwrap_or(0) > 1;
                    let partial_hash = if db_size_hit || card_size_hit {
                        Some(partial_hash_file(&f.abs_path).map_err(|e| e.to_string()))
                    } else {
                        None
                    };
                    let meta = if is_sidecar {
                        None
                    } else {
                        meta_session.extract(&f.abs_path, &f.ext)
                    };
                    PreScanItem {
                        file: f,
                        is_sidecar,
                        db_size_hit,
                        card_size_hit,
                        partial_hash,
                        meta,
                    }
                })
                .collect()
        });

        // Stage 2a (main thread): fast DB partial-hash lookup.
        // In --dry-run preview mode, a (byte_size + 128 KiB partial_hash) match is sufficient to
        // classify already-ingested files in milliseconds without reading entire cards.
        // Actual ingest (--dry-run=false) still verifies full content hashes (in parallel in Stage 2b).
        struct Stage2Candidate {
            item: PreScanItem,
            src_str: String,
            pre_partial_hash: Option<String>,
            need_full_pre_hash: bool,
        }

        let mut candidates: Vec<Stage2Candidate> = Vec::with_capacity(pre_scanned.len());
        let mut any_full_hash_needed = false;
        for item in pre_scanned {
            let src_str = item.file.abs_path.to_string_lossy().into_owned();
            let mut pre_partial_hash: Option<String> = None;
            let (partial_hit, partial_err) = match &item.partial_hash {
                Some(Ok(ph)) => {
                    let db_partial_hit = if item.db_size_hit {
                        db.has_present_content_size_and_partial(item.file.byte_size, ph)?
                    } else {
                        false
                    };
                    let card_partial_hit =
                        item.card_size_hit && !seen_partials_this_run.insert(ph.clone());
                    pre_partial_hash = Some(ph.clone());
                    (db_partial_hit || card_partial_hit, None)
                }
                Some(Err(err)) => (false, Some(err.clone())),
                None => (false, None),
            };

            if opts.dry_run {
                if let Some(err) = partial_err {
                    pb.inc(1);
                    report.errors += 1;
                    report.items.push(IngestItemResult {
                        src_path: src_str,
                        dst_rel_path: None,
                        byte_size: item.file.byte_size,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
                if partial_hit {
                    pb.inc(1);
                    skipped_count_atomic.fetch_add(1, Ordering::Relaxed);
                    report.skipped_in_catalog += 1;
                    report.items.push(IngestItemResult {
                        src_path: src_str,
                        dst_rel_path: None,
                        byte_size: item.file.byte_size,
                        status: "skipped_in_catalog".into(),
                        detail: Some(
                            "size + partial hash already present in catalog (preview fast-skip)"
                                .into(),
                        ),
                    });
                    continue;
                }
            }

            let need_full_pre_hash = !opts.dry_run && (partial_hit || partial_err.is_some());
            if need_full_pre_hash {
                any_full_hash_needed = true;
            }
            candidates.push(Stage2Candidate {
                item,
                src_str,
                pre_partial_hash,
                need_full_pre_hash,
            });
        }

        // Stage 2b (parallel): verify full content hashes for duplicate candidates across `workers`
        // threads instead of stalling on a single thread.
        let hashed_candidates: Vec<(
            Stage2Candidate,
            Option<Result<wing_photovault_core::hashing::FileHashResult, String>>,
        )> = if any_full_hash_needed {
            pool.install(|| {
                candidates
                    .into_par_iter()
                    .map(|cand| {
                        let hash_res = if cand.need_full_pre_hash {
                            Some(
                                hash_file(
                                    &cand.item.file.abs_path,
                                    cfg.hash.algorithm,
                                    cfg.hash.partial_hash_enabled,
                                )
                                .map_err(|e| e.to_string()),
                            )
                        } else {
                            None
                        };
                        (cand, hash_res)
                    })
                    .collect()
            })
        } else {
            candidates.into_iter().map(|cand| (cand, None)).collect()
        };

        // Stage 2c (main thread): deterministic DB duplicate filter + destination path conflict guard
        // before parallel copy dispatch so no two workers race on the same destination path.
        let mut copy_jobs: Vec<CopyJob> = Vec::with_capacity(hashed_candidates.len());
        for (cand, hash_res) in hashed_candidates {
            let item = cand.item;
            let f = item.file;
            let src_str = cand.src_str;
            let pre_partial_hash = cand.pre_partial_hash;

            let pre_hash = match hash_res {
                Some(Ok(h)) => {
                    let already_in_db = db.has_present_content_hash(h.algorithm, &h.hash_hex)?;
                    if already_in_db || !seen_hashes_this_run.insert(h.hash_hex.clone()) {
                        pb.inc(1);
                        skipped_count_atomic.fetch_add(1, Ordering::Relaxed);
                        report.skipped_in_catalog += 1;
                        report.items.push(IngestItemResult {
                            src_path: src_str,
                            dst_rel_path: None,
                            byte_size: f.byte_size,
                            status: "skipped_in_catalog".into(),
                            detail: Some("content hash already present in catalog".into()),
                        });
                        continue;
                    }
                    Some(h)
                }
                Some(Err(err)) => {
                    pb.inc(1);
                    report.errors += 1;
                    report.items.push(IngestItemResult {
                        src_path: src_str,
                        dst_rel_path: None,
                        byte_size: f.byte_size,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
                None => None,
            };

            let captured_at = item.meta.as_ref().and_then(|m| m.captured_at.as_deref());
            let camera_subdir = if opts.preserve_camera_dir {
                extract_camera_subdir(&f.rel_path, source_root_name)
            } else {
                None
            };
            let dst_rel_path = build_ingest_rel_path_with_camera_dir(
                layout,
                captured_at,
                f.mtime_ns,
                subdir_clean.as_deref(),
                camera_subdir.as_deref(),
                &f.file_name,
            );
            let dst_abs = match safe_join_rel_path(&dst_storage.root, &dst_rel_path, false) {
                Ok(p) => p,
                Err(err) => {
                    pb.inc(1);
                    report.errors += 1;
                    report.items.push(IngestItemResult {
                        src_path: src_str,
                        dst_rel_path: Some(dst_rel_path),
                        byte_size: f.byte_size,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
            };

            if !planned_dsts.insert(dst_abs.clone()) {
                pb.inc(1);
                report.conflicts += 1;
                report.items.push(IngestItemResult {
                    src_path: src_str,
                    dst_rel_path: Some(dst_rel_path),
                    byte_size: f.byte_size,
                    status: "conflict".into(),
                    detail: Some(
                        "multiple source files map to the same destination path (refusing overwrite)"
                            .into(),
                    ),
                });
                continue;
            }

            copy_jobs.push(CopyJob {
                file: f,
                src_str,
                is_sidecar: item.is_sidecar,
                dst_rel_path,
                dst_abs,
                pre_hash,
                pre_partial_hash,
                meta: item.meta,
            });
        }
        update_pb_msg();

        // Stage 3 (parallel): 1-pass streaming copy + flush + post-write hash verify
        // across `workers` threads so CFexpress reads overlap with NVMe flush & verification.
        let done_jobs: Vec<CopyJobDone> = pool.install(|| {
            copy_jobs
                .into_par_iter()
                .map(|job| {
                    let copy_res = verified_copy_file(
                        &job.file.abs_path,
                        &job.dst_abs,
                        cfg.hash.algorithm,
                        job.pre_hash.as_ref().map(|h| h.hash_hex.as_str()),
                        opts.dry_run,
                    );
                    let final_partial_hash = if copy_res.status == CopyStatus::Copied {
                        match job
                            .pre_hash
                            .as_ref()
                            .and_then(|h| h.partial_hash.clone())
                            .or_else(|| job.pre_partial_hash.clone())
                        {
                            Some(ph) => Some(ph),
                            None if cfg.hash.partial_hash_enabled => {
                                partial_hash_file(&job.dst_abs).ok()
                            }
                            None => None,
                        }
                    } else {
                        None
                    };

                    match copy_res.status {
                        CopyStatus::Copied => {
                            copied_count_atomic.fetch_add(1, Ordering::Relaxed);
                            bytes_copied_atomic.fetch_add(copy_res.byte_size, Ordering::Relaxed);
                        }
                        CopyStatus::WouldCopy => {
                            copied_count_atomic.fetch_add(1, Ordering::Relaxed);
                        }
                        CopyStatus::SkippedIdentical => {
                            skipped_count_atomic.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    pb.inc(1);
                    update_pb_msg();

                    CopyJobDone {
                        job,
                        copy_res,
                        final_partial_hash,
                    }
                })
                .collect()
        });

        // Stage 4 (main thread): single batched commit for operation_journal + files/assets/contents
        let mut journal_entries: Vec<JournalEntryInput> = Vec::with_capacity(done_jobs.len());
        let mut batch_inputs: Vec<UpsertFileInput> = Vec::with_capacity(done_jobs.len());

        for done in done_jobs {
            let job = done.job;
            let copy_res = done.copy_res;
            let f = job.file;

            match copy_res.status {
                CopyStatus::WouldCopy => {
                    report.would_copy += 1;
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "would_copy".into(),
                        detail: None,
                    });
                }
                CopyStatus::Copied => {
                    let final_hash_hex = match job
                        .pre_hash
                        .as_ref()
                        .map(|h| h.hash_hex.clone())
                        .or(copy_res.hash_hex)
                    {
                        Some(h) => h,
                        None => {
                            anyhow::bail!(
                                "internal invariant violation: verified_copy_file returned Copied without hash for {}",
                                job.dst_abs.display()
                            );
                        }
                    };
                    seen_hashes_this_run.insert(final_hash_hex.clone());
                    db_sizes.insert(f.byte_size);
                    report.copied += 1;
                    report.bytes_copied += copy_res.byte_size;

                    journal_entries.push(JournalEntryInput {
                        op_group_id: op_group_id.clone(),
                        op_type: "ingest".to_string(),
                        state: "committed".to_string(),
                        host_id: Some(cfg.host.id.clone()),
                        asset_id: None,
                        file_id: None,
                        src_storage_id: None,
                        src_rel_path: Some(job.src_str.clone()),
                        dst_storage_id: Some(dst_storage.id.clone()),
                        dst_rel_path: Some(job.dst_rel_path.clone()),
                        expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                        expected_hash: Some(final_hash_hex.clone()),
                        actual_hash: Some(final_hash_hex.clone()),
                        byte_size: Some(f.byte_size as i64),
                        error_message: None,
                    });

                    let file_role = if job.is_sidecar {
                        FileRole::Sidecar
                    } else {
                        dst_storage.tier.default_file_role()
                    };
                    batch_inputs.push(UpsertFileInput {
                        storage_id: dst_storage.id.clone(),
                        rel_path: job.dst_rel_path.clone(),
                        file_name: f.file_name,
                        file_stem: f.file_stem,
                        ext: f.ext,
                        byte_size: f.byte_size,
                        mtime_ns: f.mtime_ns,
                        ctime_ns: f.ctime_ns,
                        media_kind: f.media_kind,
                        format: f.format,
                        role: file_role,
                        hash_algo: cfg.hash.algorithm,
                        hash_hex: final_hash_hex,
                        partial_hash: done.final_partial_hash,
                        metadata: job.meta,
                    });
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "copied".into(),
                        detail: None,
                    });
                }
                CopyStatus::SkippedIdentical => {
                    let identical_hash = job
                        .pre_hash
                        .as_ref()
                        .map(|h| h.hash_hex.clone())
                        .or(copy_res.hash_hex);
                    report.skipped_identical += 1;
                    if !opts.dry_run {
                        journal_entries.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "ingest".to_string(),
                            state: "committed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: None,
                            file_id: None,
                            src_storage_id: None,
                            src_rel_path: Some(job.src_str.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(job.dst_rel_path.clone()),
                            expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                            expected_hash: identical_hash.clone(),
                            actual_hash: identical_hash,
                            byte_size: Some(f.byte_size as i64),
                            error_message: None,
                        });
                    }
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "skipped_identical".into(),
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::ConflictDifferentContent => {
                    report.conflicts += 1;
                    if !opts.dry_run {
                        journal_entries.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "ingest".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: None,
                            file_id: None,
                            src_storage_id: None,
                            src_rel_path: Some(job.src_str.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(job.dst_rel_path.clone()),
                            expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                            expected_hash: job.pre_hash.as_ref().map(|h| h.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(f.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::MissingSource | CopyStatus::Failed => {
                    report.errors += 1;
                    if !opts.dry_run {
                        journal_entries.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "ingest".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: None,
                            file_id: None,
                            src_storage_id: None,
                            src_rel_path: Some(job.src_str.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(job.dst_rel_path.clone()),
                            expected_algo: Some(cfg.hash.algorithm.as_str().to_string()),
                            expected_hash: job.pre_hash.as_ref().map(|h| h.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(f.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(IngestItemResult {
                        src_path: job.src_str,
                        dst_rel_path: Some(job.dst_rel_path),
                        byte_size: copy_res.byte_size,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }
        }

        if !opts.dry_run {
            db.insert_journal_entries_batch(&journal_entries)?;
            if let Some(sid) = scan_run_id {
                if !batch_inputs.is_empty() {
                    let (a, u) = db.upsert_scanned_batch(&batch_inputs, sid)?;
                    added_total += a;
                    updated_total += u;
                }
            }
        }
    }
    pb.finish_and_clear();

    // All batches were flushed per chunk; run final RAW+JPEG & sidecar pairing sweeps.
    let mut ingested_inputs: Vec<UpsertFileInput> = Vec::new();

    // Flush any remaining ingested files into DB, pair RAW+JPEG, and close scan_run
    if let Some(sid) = scan_run_id {
        if !ingested_inputs.is_empty() {
            let (a, u) = db.upsert_scanned_batch(&ingested_inputs, sid)?;
            added_total += a;
            updated_total += u;
            ingested_inputs.clear();
        }
        if added_total + updated_total > 0 {
            let pr = db.pair_raw_jpeg_assets(&dst_storage.id)?;
            let sr = db.link_sidecar_files(&dst_storage.id)?;
            report.raw_jpeg_merged = pr.pairs_merged;
            report.sidecars_linked = sr.linked;
        }
        db.finish_scan_run(
            &ScanRunSummary {
                scan_run_id: sid,
                storage_id: dst_storage.id.clone(),
                mode: "ingest".to_string(),
                status: "completed".to_string(),
                files_scanned: report.discovered,
                files_added: added_total,
                files_updated: updated_total,
                files_skipped: report.skipped_in_catalog + report.skipped_identical,
                files_missing: 0,
                bytes_hashed: report.bytes_copied,
                error_count: report.errors + report.conflicts,
                raw_jpeg_merged: report.raw_jpeg_merged,
            },
            None,
        )?;
        if added_total + updated_total > 0 {
            refresh_summaries_with_spinner(&db, opts.quiet);
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();

    if opts.emit_output {
        match format {
            OutputFormat::Json => {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
            OutputFormat::Jsonl => {
                for item in &report.items {
                    println!("{}", serde_json::to_string(item)?);
                }
            }
            OutputFormat::Text => {
                let prefix = if report.dry_run { "[dry-run] " } else { "" };
                println!(
                    "{prefix}Import {} -> [{}] ({:.2}s): discovered={} copied={} would_copy={} skipped_in_catalog={} skipped_identical={} conflicts={} errors={} bytes={} paired={}",
                    report.source,
                    report.dst_storage_id,
                    report.elapsed_ms as f64 / 1000.0,
                    report.discovered,
                    report.copied,
                    report.would_copy,
                    report.skipped_in_catalog,
                    report.skipped_identical,
                    report.conflicts,
                    report.errors,
                    human_bytes(report.bytes_copied),
                    report.raw_jpeg_merged
                );
                for item in report.items.iter().take(30) {
                    let dst = item.dst_rel_path.as_deref().unwrap_or("-");
                    let detail = item
                        .detail
                        .as_deref()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default();
                    println!("  - [{:<18}] {} -> {}{}", item.status, item.src_path, dst, detail);
                }
                if report.items.len() > 30 {
                    println!("  ... and {} more item(s)", report.items.len() - 30);
                }
            }
        }
    }

    Ok(report)
}


pub(crate) fn cmd_import(
    config_path: &Path,
    args: &ImportArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let source = &args.source;
    let to_override = args.to.as_deref();
    let subdir = args.event.as_deref();
    let preserve_camera_dir = !args.no_camera_dir;
    let include_sidecars = !args.no_sidecars;
    let _ = args.yes;

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    let dst_id = if let Some(explicit) = to_override {
        explicit.to_string()
    } else {
        let auto = ux::select_default_import_target(&cfg).ok_or_else(|| {
            anyhow::anyhow!(
                "オンラインの書き込み可能ストレージが見つかりません（--to で明示するか `wingpv setup` で登録してください）"
            )
        })?;
        if matches!(format, OutputFormat::Text) {
            println!(
                "取り込み先を自動選択しました: [{}] ({})",
                auto.id,
                auto.root.display()
            );
        }
        auto.id.clone()
    };

    // Non-destructive append-only import: start immediately (preview only when `-n/--dry-run` is specified)
    if matches!(format, OutputFormat::Text) {
        if args.dry_run {
            println!(
                "=== 取り込みプレビュー: {} -> [{}] ===",
                source.display(),
                dst_id
            );
        } else {
            println!(
                "=== 取り込み実行: {} -> [{}] ===",
                source.display(),
                dst_id
            );
        }
    }
    let report = cmd_ingest(
        config_path,
        IngestOpts {
            source,
            dst_storage_id: &dst_id,
            date_layout_raw: &args.layout,
            subdir,
            preserve_camera_dir,
            include_sidecars,
            workers_override: args.workers,
            dry_run: args.dry_run,
            quiet,
            emit_output: true,
        },
        format,
    )?;
    if !args.dry_run && report.errors > 0 {
        anyhow::bail!(
            "import finished with {} error(s) (see details above or run `wingpv journal --state failed`)",
            report.errors
        );
    }
    Ok(())
}


