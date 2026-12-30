use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use serde::Serialize;
use wing_photovault_core::config::Config;
use wing_photovault_core::copy::{verified_copy_file, CopyStatus, VerifiedCopyResult};
use wing_photovault_core::hashing::partial_hash_file;
use wing_photovault_core::ingest::{sanitize_subdir_suffix, IngestDateLayout};
use wing_photovault_core::metadata::MetadataSession;
use wing_photovault_core::model::{FileRole, StorageStatus};
use wing_photovault_core::safety_lock::LockMode;
use wing_photovault_core::scanner::DiscoveredFile;
use wing_photovault_db::{
    ControlRequest, JobPriority, JobProgressUpdate, JournalEntryInput, JournalOpType, JournalState,
    ResumePolicy, ScanRunSummary, UpsertFileInput,
};

use crate::cli::OutputFormat;
use crate::common::job_session::{JobSession, JobSessionSpec};
use crate::common::{catalog, human_bytes, refresh_summaries_with_spinner};
use crate::storage_guard::{
    check_storage_policy, ensure_storage_online, verify_storage_volume, StoragePolicy,
};

use super::plan::{
    discover_ingest_files, plan_ingest_chunk, CopyJob, IngestPlanContext, IngestPlanState,
};
use super::render::render_ingest_report;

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

struct CopyJobDone {
    job: CopyJob,
    copy_res: VerifiedCopyResult,
    final_partial_hash: Option<String>,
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
        anyhow::bail!(
            "import source directory does not exist: {}",
            opts.source.display()
        );
    }

    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == opts.dst_storage_id) else {
        anyhow::bail!(
            "destination storage '{}' is not configured in {}",
            opts.dst_storage_id,
            config_path.display()
        );
    };

    // Fail Closed: never ingest into read_only, backup tier, or external backup storages.
    check_storage_policy(dst_storage, StoragePolicy::ManagedWrite, "destination")?;
    ensure_storage_online(dst_storage, "destination")?;

    if opts.dry_run && !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let op_group_id = format!("import-{}", chrono::Utc::now().timestamp_millis());
    let (mut job_session, db): (Option<JobSession>, _) = if !opts.dry_run {
        let declared_resources = JobSessionSpec::declare_resources(
            LockMode::Shared,
            vec![(dst_storage.id.clone(), LockMode::Exclusive)],
        );
        let args_json = std::fs::canonicalize(opts.source)
            .ok()
            .and_then(|abs_src| {
                let abs_str = abs_src.to_string_lossy().into_owned();
                let mut argv = vec!["import".to_string()];
                if abs_str.starts_with('-') {
                    argv.push("--".to_string());
                }
                argv.push(abs_str);
                argv.push(format!("--to={}", dst_storage.id));
                if let Some(ev) = opts.subdir.filter(|s| !s.is_empty()) {
                    argv.push(format!("--event={ev}"));
                }
                argv.push(format!("--layout={}", opts.date_layout_raw));
                if !opts.preserve_camera_dir {
                    argv.push("--no-camera-dir".to_string());
                }
                if !opts.include_sidecars {
                    argv.push("--no-sidecars".to_string());
                }
                if let Some(w) = opts.workers_override.filter(|&n| n > 0) {
                    argv.push(format!("--workers={w}"));
                }
                crate::commands::jobs::build_resumable_args_json("import", argv)
            })
            .unwrap_or_else(|| {
                serde_json::json!({
                    "source": opts.source.to_string_lossy(),
                    "dst_storage_id": dst_storage.id,
                    "date_layout": opts.date_layout_raw,
                    "subdir": opts.subdir,
                    "preserve_camera_dir": opts.preserve_camera_dir,
                    "include_sidecars": opts.include_sidecars,
                })
                .to_string()
            });
        let (session, db) = JobSession::start(
            &cfg,
            JobSessionSpec {
                op_type: "import".to_string(),
                op_group_id: Some(op_group_id.clone()),
                args_json,
                priority: JobPriority::High,
                resume_policy: ResumePolicy::Manual,
                catalog_lock: LockMode::Shared,
                initial_storage_locks: vec![(dst_storage.id.clone(), LockMode::Exclusive)],
                declared_resources,
                progress_unit: "files".to_string(),
            },
        )?;
        (Some(session), db)
    } else {
        (None, catalog::preview(&cfg)?)
    };

    // Enforce volume_id identity on destination storage if configured/recorded
    verify_storage_volume(&db, dst_storage, "destination")?;
    let op_group_id = job_session
        .as_ref()
        .and_then(|s| s.op_group_id())
        .map(str::to_string)
        .unwrap_or(op_group_id);

    // Ensure destination storage row exists in DB before inserting journal entries (FK constraint)
    if !opts.dry_run {
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
    }

    let (card_files, discovery_errors) =
        discover_ingest_files(&cfg, opts.source, opts.include_sidecars);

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
        errors: discovery_errors,
        bytes_copied: 0,
        raw_jpeg_merged: 0,
        sidecars_linked: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    // Pre-count file sizes on the card so we only read partial/full hashes when a size
    // collision exists either in the DB (`idx_contents_size`) or within the card itself.
    let mut card_size_counts: HashMap<u64, usize> = HashMap::with_capacity(card_files.len());
    for f in &card_files {
        *card_size_counts.entry(f.byte_size).or_insert(0) += 1;
    }

    let mut plan_state = IngestPlanState {
        seen_hashes_this_run: HashSet::new(),
        seen_partials_this_run: HashSet::new(),
        planned_dsts: HashSet::new(),
        db_sizes: db.load_present_content_sizes()?,
        card_size_counts,
    };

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
        Some(db.start_scan_run(&dst_storage.id, "import")?)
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

    let plan_ctx = IngestPlanContext {
        cfg: &cfg,
        dst_storage,
        layout,
        subdir_clean: subdir_clean.as_deref(),
        preserve_camera_dir: opts.preserve_camera_dir,
        source_root_name,
        dry_run: opts.dry_run,
        meta_session: &meta_session,
    };

    let mut remaining = card_files.into_iter();
    let mut stopped_by_control: Option<ControlRequest> = None;
    loop {
        if let Some(session) = job_session.as_mut() {
            let ctrl = session.poll_control_now();
            if ctrl != ControlRequest::None {
                stopped_by_control = Some(ctrl);
                break;
            }
        }

        let chunk: Vec<DiscoveredFile> = remaining.by_ref().take(batch_size).collect();
        if chunk.is_empty() {
            break;
        }

        let copy_jobs = plan_ingest_chunk(
            chunk,
            &pool,
            &db,
            &plan_ctx,
            &mut plan_state,
            &pb,
            &skipped_count_atomic,
            &mut report,
        )?;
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
                    plan_state.seen_hashes_this_run.insert(final_hash_hex.clone());
                    plan_state.db_sizes.insert(f.byte_size);
                    report.copied += 1;
                    report.bytes_copied += copy_res.byte_size;

                    journal_entries.push(
                        import_journal_base(
                            &op_group_id,
                            &cfg.host.id,
                            &job.src_str,
                            &dst_storage.id,
                            &job.dst_rel_path,
                            cfg.hash.algorithm.as_str(),
                            Some(final_hash_hex.clone()),
                            f.byte_size,
                        )
                        .finish_committed(Some(final_hash_hex.clone())),
                    );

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
                        journal_entries.push(
                            import_journal_base(
                                &op_group_id,
                                &cfg.host.id,
                                &job.src_str,
                                &dst_storage.id,
                                &job.dst_rel_path,
                                cfg.hash.algorithm.as_str(),
                                identical_hash.clone(),
                                f.byte_size,
                            )
                            .finish_committed(identical_hash),
                        );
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
                        journal_entries.push(
                            import_journal_base(
                                &op_group_id,
                                &cfg.host.id,
                                &job.src_str,
                                &dst_storage.id,
                                &job.dst_rel_path,
                                cfg.hash.algorithm.as_str(),
                                job.pre_hash.as_ref().map(|h| h.hash_hex.clone()),
                                f.byte_size,
                            )
                            .finish_failed(None, copy_res.detail.clone()),
                        );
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
                        journal_entries.push(
                            import_journal_base(
                                &op_group_id,
                                &cfg.host.id,
                                &job.src_str,
                                &dst_storage.id,
                                &job.dst_rel_path,
                                cfg.hash.algorithm.as_str(),
                                job.pre_hash.as_ref().map(|h| h.hash_hex.clone()),
                                f.byte_size,
                            )
                            .finish_failed(None, copy_res.detail.clone()),
                        );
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
                    let report = db.upsert_scanned_batch(&batch_inputs, sid)?;
                    added_total += report.added;
                    updated_total += report.updated;
                }
            }
            if let Some(session) = job_session.as_mut() {
                let done_count = report.copied
                    + report.skipped_in_catalog
                    + report.skipped_identical
                    + report.conflicts
                    + report.errors;
                session.report_progress(JobProgressUpdate {
                    phase: Some(format!("importing:{}", dst_storage.id)),
                    progress_done: done_count,
                    progress_total: Some(total),
                    progress_unit: Some("files".to_string()),
                    bytes_done: report.bytes_copied,
                    bytes_total: None,
                    rate_bps: None,
                    eta_secs: None,
                    message: None,
                });
            }
        }
    }
    pb.finish_and_clear();

    // All batches were flushed per chunk; run final RAW+JPEG & sidecar pairing sweeps.
    if let Some(sid) = scan_run_id {
        if added_total + updated_total > 0 {
            let pr = db.pair_raw_jpeg_assets(&dst_storage.id)?;
            let sr = db.link_sidecar_files(&dst_storage.id)?;
            report.raw_jpeg_merged = pr.pairs_merged;
            report.sidecars_linked = sr.linked;
        }
        let scan_status = match stopped_by_control {
            Some(ControlRequest::Pause) => "paused",
            Some(ControlRequest::Cancel) => "cancelled",
            _ => "completed",
        };
        db.finish_scan_run(
            &ScanRunSummary {
                relocations: Vec::new(),
                scan_run_id: sid,
                storage_id: dst_storage.id.clone(),
                mode: "import".to_string(),
                status: scan_status.to_string(),
                files_scanned: report.discovered,
                files_added: added_total,
                files_updated: updated_total,
                files_skipped: report.skipped_in_catalog + report.skipped_identical,
                files_missing: 0,
                bytes_hashed: report.bytes_copied,
                error_count: report.errors + report.conflicts,
                raw_jpeg_merged: report.raw_jpeg_merged,
            },
            stopped_by_control.map(|_| "stopped by job control request"),
        )?;
        if added_total + updated_total > 0 {
            refresh_summaries_with_spinner(&db, opts.quiet);
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();

    // Close the SQLite catalog connection before releasing Catalog(Shared).
    drop(db);

    if let Some(session) = job_session {
        if let Some(ctrl) = stopped_by_control {
            session.finish_control(ctrl, Some("import stopped by control request"));
        } else if report.errors > 0 || report.conflicts > 0 {
            session.finish_failed(Some("import completed with errors or conflicts"), Some("IMPORT_ERRORS"));
        } else {
            session.finish_completed(None);
        }
    }

    if opts.emit_output {
        render_ingest_report(&report, format)?;
    }

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn import_journal_base(
    op_group_id: &str,
    host_id: &str,
    src_str: &str,
    dst_storage_id: &str,
    dst_rel_path: &str,
    expected_algo: &str,
    expected_hash: Option<String>,
    byte_size: u64,
) -> JournalEntryInput {
    JournalEntryInput::new(op_group_id, JournalOpType::Import, JournalState::Planned)
        .with_host(host_id)
        .with_src(None, Some(src_str.to_string()))
        .with_dst(
            Some(dst_storage_id.to_string()),
            Some(dst_rel_path.to_string()),
        )
        .with_expected_hash(expected_algo, expected_hash)
        .with_byte_size(byte_size)
}
