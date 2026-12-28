use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{safe_join_rel_path, verified_copy_file, CopyStatus, VerifiedCopyResult};
use wing_photovault_core::model::{HashAlgorithm, StorageStatus, StorageTier};
use wing_photovault_core::safety_lock::{LockMode, SafetyLockGuard};
use wing_photovault_db::{
    ControlRequest, JobPriority, JobProgressUpdate, JobResourceSpec, JobState, JournalEntryInput,
    JournalOpType, JournalState, ResourceKind, ResumePolicy,
};

use crate::cli::OutputFormat;
use crate::common::job_session::{JobSession, JobSessionSpec};
use crate::common::{
    catalog, human_bytes, parse_hash_algo_str, prune_empty_parent_dirs, refresh_summaries_with_spinner,
};
use crate::storage_guard::{
    check_storage_policy, ensure_storage_online, verify_storage_volume, StoragePolicy,
};
use crate::ux;

use super::plan::MoveExecutionPlan;
use super::render::{print_move_report, MoveItemResult, MoveReport};

/// Execution-only options (decoupled from candidate selection).
#[derive(Debug, Clone, Copy)]
pub(crate) struct MoveExecOptions {
    pub(crate) workers_override: Option<usize>,
    pub(crate) yes: bool,
    pub(crate) dry_run: bool,
    pub(crate) quiet: bool,
}

/// Shared executor for both regular move and move --cascade steps.
///
/// Re-verifies storage policies, online status, and .wing-volume-id at execution time
/// without re-evaluating selection filters.
pub(crate) fn execute_move_plan(
    cfg: &Config,
    config_path: &Path,
    plan: MoveExecutionPlan,
    exec_opts: MoveExecOptions,
    format: OutputFormat,
    print_report: bool,
) -> Result<MoveReport> {
    let started = Instant::now();
    if plan.from_storage_id == plan.to_storage_id {
        anyhow::bail!("source and destination storages must be different");
    }
    if let Some(0) = exec_opts.workers_override {
        anyhow::bail!("--workers must be >= 1");
    }

    let Some(src_storage) = cfg.storages.iter().find(|s| s.id == plan.from_storage_id) else {
        anyhow::bail!(
            "source storage '{}' is not configured in {}",
            plan.from_storage_id,
            config_path.display()
        );
    };
    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == plan.to_storage_id) else {
        anyhow::bail!(
            "destination storage '{}' is not configured in {}",
            plan.to_storage_id,
            config_path.display()
        );
    };

    // Fail Closed: re-verify storage policy and online state at execution time.
    for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
        check_storage_policy(st, StoragePolicy::TierMove, label)?;
        ensure_storage_online(st, label)?;
    }

    // Pre-flight read-only volume identity check before interactive confirmation / dry-run output.
    {
        let db_pre = catalog::preview(cfg)?;
        for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
            verify_storage_volume(&db_pre, st, label)?;
        }
    }

    let actionable_bytes = plan.actionable_bytes();
    let actionable = plan.actionable;
    let mut report = MoveReport {
        dry_run: exec_opts.dry_run,
        from_storage_id: src_storage.id.clone(),
        to_storage_id: dst_storage.id.clone(),
        selected_folders: plan.selected_folders,
        actionable_files: actionable.len(),
        actionable_bytes,
        moved: 0,
        moved_bytes: 0,
        skipped_unbacked: plan.skipped_unbacked,
        skipped_pinned: plan.skipped_pinned,
        conflicts: 0,
        errors: 0,
        elapsed_ms: 0,
        stopped_by_control: false,
        items: Vec::new(),
    };

    if exec_opts.dry_run || actionable.is_empty() {
        if !exec_opts.dry_run && actionable.is_empty() && crate::common::job_session::has_adopted_job()
        {
            let op_group_id = format!("move-{}", chrono::Utc::now().timestamp_millis());
            let storage_locks = vec![
                (src_storage.id.clone(), LockMode::Exclusive),
                (dst_storage.id.clone(), LockMode::Exclusive),
            ];
            let declared_resources =
                JobSessionSpec::declare_resources(LockMode::Shared, storage_locks.clone());
            let (job_session, db) = JobSession::start(
                cfg,
                JobSessionSpec {
                    op_type: "move".to_string(),
                    op_group_id: Some(op_group_id),
                    args_json: serde_json::json!({
                        "from_storage_id": src_storage.id,
                        "to_storage_id": dst_storage.id,
                        "selected_folders": report.selected_folders,
                        "actionable_files": 0usize,
                    })
                    .to_string(),
                    priority: JobPriority::Normal,
                    resume_policy: ResumePolicy::Manual,
                    catalog_lock: LockMode::Shared,
                    initial_storage_locks: storage_locks,
                    declared_resources,
                    progress_unit: "files".to_string(),
                },
            )?;
            drop(db);
            job_session.finish_completed(Some("no actionable files to move"));
        }
        for c in &actionable {
            report.items.push(MoveItemResult {
                file_id: c.file_id,
                asset_id: c.asset_id,
                rel_path: c.rel_path.clone(),
                byte_size: c.byte_size.max(0) as u64,
                status: "would_move".into(),
                detail: None,
            });
        }
        report.elapsed_ms = started.elapsed().as_millis();
        if print_report {
            print_move_report(&report, format)?;
        }
        return Ok(report);
    }

    if !exec_opts.yes {
        if !matches!(format, OutputFormat::Text) {
            anyhow::bail!(
                "structured output mode (--format json|jsonl) requires --yes to execute move without interactive prompt (Fail Closed)"
            );
        }
        if !ux::confirm_yes_no(&format!(
            "[{}] -> [{}] へ {} フォルダ / {} ファイル（{}）を移動しますか？（コピー検証後に元ファイルを削除します）",
            src_storage.id,
            dst_storage.id,
            report.selected_folders.len(),
            actionable.len(),
            human_bytes(actionable_bytes)
        ))? {
            eprintln!("移動をキャンセルしました。");
            return Ok(report);
        }
    }

    let default_workers = cfg
        .performance
        .workers_for_storage(src_storage)
        .min(cfg.performance.workers_for_storage(dst_storage))
        .max(1);
    let workers = exec_opts
        .workers_override
        .map(|n| n.clamp(1, 64))
        .unwrap_or(default_workers);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .context("failed to build move worker pool")?;

    let op_group_id = format!("move-{}", chrono::Utc::now().timestamp_millis());
    let storage_locks = vec![
        (src_storage.id.clone(), LockMode::Exclusive),
        (dst_storage.id.clone(), LockMode::Exclusive),
    ];
    let declared_resources =
        JobSessionSpec::declare_resources(LockMode::Shared, storage_locks.clone());
    let (mut job_session, mut db) = JobSession::start(
        cfg,
        JobSessionSpec {
            op_type: "move".to_string(),
            op_group_id: Some(op_group_id.clone()),
            args_json: serde_json::json!({
                "from_storage_id": src_storage.id,
                "to_storage_id": dst_storage.id,
                "selected_folders": report.selected_folders,
                "actionable_files": actionable.len(),
            })
            .to_string(),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Manual,
            catalog_lock: LockMode::Shared,
            initial_storage_locks: storage_locks,
            declared_resources,
            progress_unit: "files".to_string(),
        },
    )?;

    // Fail Closed: re-verify policy, online state, and volume_id AFTER acquiring locks and
    // returning from any interactive confirmation prompt, before any DB mutation or journal write.
    for (label, st) in [("source", src_storage), ("destination", dst_storage)] {
        check_storage_policy(st, StoragePolicy::TierMove, label)?;
        ensure_storage_online(st, label)?;
        verify_storage_volume(&db, st, label)?;
    }
    db.upsert_storage(src_storage, &cfg.host.id, StorageStatus::Online)?;
    db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
    let op_group_id = job_session
        .op_group_id()
        .map(str::to_string)
        .unwrap_or(op_group_id);

    let total = actionable.len() as u64;
    let pb = if exec_opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] move {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let bytes_moved_atomic = AtomicU64::new(0);
    let moved_count_atomic = AtomicU64::new(0);

    struct MovePlanned {
        cand: wing_photovault_db::MoveCandidateRow,
        src_abs: PathBuf,
        dst_abs: PathBuf,
        algo: HashAlgorithm,
    }

    struct MoveJob {
        cand: wing_photovault_db::MoveCandidateRow,
        journal_id: i64,
        src_abs: PathBuf,
        dst_abs: PathBuf,
        algo: HashAlgorithm,
    }

    let mut planned: Vec<MovePlanned> = Vec::with_capacity(actionable.len());
    for cand in actionable {
        let src_abs = match safe_join_rel_path(&src_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(MoveItemResult {
                    file_id: cand.file_id,
                    asset_id: cand.asset_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size.max(0) as u64,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(MoveItemResult {
                    file_id: cand.file_id,
                    asset_id: cand.asset_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size.max(0) as u64,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let algo = match cand.hash_algo.as_str() {
            "sha256" => HashAlgorithm::Sha256,
            _ => HashAlgorithm::Blake3,
        };
        planned.push(MovePlanned {
            cand,
            src_abs,
            dst_abs,
            algo,
        });
    }

    // Process in bounded chunks so DB commits, journal entries, and source removals stay
    // incremental and resumable. Inserting `Planned` journal rows per chunk ensures pausing
    // between chunks leaves zero pending `Planned` rows for unstarted files (ADR 0013 §3).
    let chunk_size = 64usize;
    let mut planned_iter = planned.into_iter();
    let mut stopped_by_control: Option<ControlRequest> = None;
    loop {
        let ctrl = job_session.poll_control_now();
        if ctrl != ControlRequest::None {
            stopped_by_control = Some(ctrl);
            break;
        }
        let chunk_planned: Vec<MovePlanned> = planned_iter.by_ref().take(chunk_size).collect();
        if chunk_planned.is_empty() {
            break;
        }
        let mut chunk: Vec<MoveJob> = Vec::with_capacity(chunk_planned.len());
        for p in chunk_planned {
            let jid = db.insert_journal_entry(&JournalEntryInput {
                op_group_id: op_group_id.clone(),
                op_type: JournalOpType::Move,
                state: JournalState::Planned,
                host_id: Some(cfg.host.id.clone()),
                asset_id: p.cand.asset_id,
                file_id: Some(p.cand.file_id),
                src_storage_id: Some(src_storage.id.clone()),
                src_rel_path: Some(p.cand.rel_path.clone()),
                dst_storage_id: Some(dst_storage.id.clone()),
                dst_rel_path: Some(p.cand.rel_path.clone()),
                expected_algo: Some(p.cand.hash_algo.clone()),
                expected_hash: p.cand.hash_hex.clone(),
                actual_hash: None,
                byte_size: Some(p.cand.byte_size),
                error_message: None,
            })?;
            chunk.push(MoveJob {
                cand: p.cand,
                journal_id: jid,
                src_abs: p.src_abs,
                dst_abs: p.dst_abs,
                algo: p.algo,
            });
        }
        let copied_chunk: Vec<(MoveJob, VerifiedCopyResult)> = pool.install(|| {
            chunk
                .into_par_iter()
                .map(|job| {
                    let res = verified_copy_file(
                        &job.src_abs,
                        &job.dst_abs,
                        job.algo,
                        job.cand.hash_hex.as_deref(),
                        false,
                    );
                    if matches!(res.status, CopyStatus::Copied | CopyStatus::SkippedIdentical) {
                        moved_count_atomic.fetch_add(1, Ordering::Relaxed);
                        bytes_moved_atomic.fetch_add(res.byte_size, Ordering::Relaxed);
                    }
                    pb.inc(1);
                    let elapsed_s = started.elapsed().as_secs_f64().max(0.001);
                    let b = bytes_moved_atomic.load(Ordering::Relaxed);
                    pb.set_message(format!(
                        "moved={} ({}, {:.1} MB/s)",
                        moved_count_atomic.load(Ordering::Relaxed),
                        human_bytes(b),
                        (b as f64 / 1_000_000.0) / elapsed_s
                    ));
                    (job, res)
                })
                .collect()
        });

        for (job, copy_res) in copied_chunk {
            match copy_res.status {
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    // Destination is written, flushed, and hash-verified; record 'verified' before removing source
                    let Some(verified_hash) = copy_res
                        .hash_hex
                        .as_deref()
                        .or(job.cand.hash_hex.as_deref())
                    else {
                        let msg = format!(
                            "missing verified hash before source removal for {} (Fail Closed)",
                            job.src_abs.display()
                        );
                        let _ = db.update_journal_state(
                            job.journal_id,
                            JournalState::Failed,
                            None,
                            Some(&msg),
                        );
                        report.errors += 1;
                        report.items.push(MoveItemResult {
                            file_id: job.cand.file_id,
                            asset_id: job.cand.asset_id,
                            rel_path: job.cand.rel_path,
                            byte_size: job.cand.byte_size.max(0) as u64,
                            status: "error".into(),
                            detail: Some(msg),
                        });
                        continue;
                    };
                    db.update_journal_state(job.journal_id, JournalState::Verified, Some(verified_hash), None)?;

                    // Spec 12.1 Step 7: re-verify source right before deleting it so external edits
                    // or replacements during/after copy are never lost.
                    match verify_source_before_delete(
                        &job.src_abs,
                        &job.dst_abs,
                        job.algo,
                        verified_hash,
                    ) {
                        SourcePreDeleteCheck::Match => {}
                        SourcePreDeleteCheck::Modified {
                            actual_hash: current_hash,
                            reason,
                        } => {
                            let _ = db.update_journal_state(
                                job.journal_id,
                                JournalState::Failed,
                                Some(&current_hash),
                                Some(&reason),
                            );
                            report.conflicts += 1;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: job.cand.byte_size.max(0) as u64,
                                status: "conflict".into(),
                                detail: Some(reason),
                            });
                            continue;
                        }
                        SourcePreDeleteCheck::Error(msg) => {
                            let _ = db.update_journal_state(
                                job.journal_id,
                                JournalState::Failed,
                                Some(verified_hash),
                                Some(&msg),
                            );
                            report.errors += 1;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: job.cand.byte_size.max(0) as u64,
                                status: "error".into(),
                                detail: Some(msg),
                            });
                            continue;
                        }
                    }

                    match std::fs::remove_file(&job.src_abs) {
                        Ok(()) => {
                            prune_empty_parent_dirs(&job.src_abs, &src_storage.root);
                            db.commit_moved_file(
                                job.cand.file_id,
                                &dst_storage.id,
                                &job.cand.rel_path,
                                job.journal_id,
                            )?;
                            let sz = job.cand.byte_size.max(0) as u64;
                            report.moved += 1;
                            report.moved_bytes += sz;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: sz,
                                status: "moved".into(),
                                detail: None,
                            });
                        }
                        Err(err) => {
                            let msg = format!(
                                "destination verified, but failed to remove source {}: {err}",
                                job.src_abs.display()
                            );
                            let _ = db.update_journal_state(
                                job.journal_id,
                                JournalState::Failed,
                                Some(verified_hash),
                                Some(&msg),
                            );
                            report.errors += 1;
                            report.items.push(MoveItemResult {
                                file_id: job.cand.file_id,
                                asset_id: job.cand.asset_id,
                                rel_path: job.cand.rel_path,
                                byte_size: job.cand.byte_size.max(0) as u64,
                                status: "error".into(),
                                detail: Some(msg),
                            });
                        }
                    }
                }
                CopyStatus::ConflictDifferentContent => {
                    let _ = db.update_journal_state(
                        job.journal_id,
                        JournalState::Failed,
                        None,
                        copy_res.detail.as_deref(),
                    );
                    report.conflicts += 1;
                    report.items.push(MoveItemResult {
                        file_id: job.cand.file_id,
                        asset_id: job.cand.asset_id,
                        rel_path: job.cand.rel_path,
                        byte_size: job.cand.byte_size.max(0) as u64,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                _ => {
                    let _ = db.update_journal_state(
                        job.journal_id,
                        JournalState::Failed,
                        None,
                        copy_res.detail.as_deref(),
                    );
                    report.errors += 1;
                    report.items.push(MoveItemResult {
                        file_id: job.cand.file_id,
                        asset_id: job.cand.asset_id,
                        rel_path: job.cand.rel_path,
                        byte_size: job.cand.byte_size.max(0) as u64,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }
        }

        let done_count = (report.moved + report.conflicts + report.errors) as u64;
        job_session.report_progress(JobProgressUpdate {
            phase: Some(format!("moving:{}->{}", src_storage.id, dst_storage.id)),
            progress_done: done_count,
            progress_total: Some(total),
            progress_unit: Some("files".to_string()),
            bytes_done: report.moved_bytes,
            bytes_total: Some(actionable_bytes),
            rate_bps: None,
            eta_secs: None,
            message: None,
        });
    }
    pb.finish_and_clear();

    if report.moved > 0 {
        refresh_summaries_with_spinner(&db, exec_opts.quiet);
    }

    report.elapsed_ms = started.elapsed().as_millis();

    // Close the SQLite catalog connection before releasing Catalog(Shared).
    drop(db);

    let final_state = if let Some(ctrl) = stopped_by_control {
        job_session.finish_control(ctrl, Some("move stopped by control request"))
    } else if report.errors > 0 || report.conflicts > 0 {
        job_session.finish_failed(
            Some("move completed with errors or conflicts"),
            Some("MOVE_ERRORS"),
        )
    } else {
        job_session.finish_completed(None)
    };
    // Propagate stop if either a loop poll stopped execution, a concurrent Cancel won during
    // finalization (e.g. during refresh_summaries_with_spinner), or finalization failed.
    report.stopped_by_control = stopped_by_control.is_some()
        || matches!(
            final_state,
            None | Some(JobState::Paused | JobState::Cancelled)
        );
    if print_report {
        print_move_report(&report, format)?;
    }
    Ok(report)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ArchiveEvictOutcome {
    pub(crate) removed: usize,
    pub(crate) freed_bytes: u64,
    pub(crate) stopped_by_control: bool,
}

pub(crate) fn evict_backed_archive_folder(
    cfg: &Config,
    storage: &StorageConfig,
    folder: &str,
) -> Result<ArchiveEvictOutcome> {
    check_storage_policy(storage, StoragePolicy::ArchiveEvict, "archive")?;
    ensure_storage_online(storage, "archive")?;

    let op_group_id = format!("cascade-evict-{}", chrono::Utc::now().timestamp_millis());
    let storage_locks = vec![(storage.id.clone(), LockMode::Exclusive)];
    let declared_resources =
        JobSessionSpec::declare_resources(LockMode::Shared, storage_locks.clone());
    let (mut job_session, mut db) = JobSession::start_with_db_opener(
        cfg,
        JobSessionSpec {
            op_type: "archive-evict".to_string(),
            op_group_id: Some(op_group_id.clone()),
            args_json: serde_json::json!({
                "storage_id": storage.id,
                "folder": folder,
            })
            .to_string(),
            priority: JobPriority::Normal,
            resume_policy: ResumePolicy::Manual,
            catalog_lock: LockMode::Shared,
            initial_storage_locks: storage_locks,
            declared_resources,
            progress_unit: "files".to_string(),
        },
        catalog::open,
    )?;

    ensure_storage_online(storage, "archive")?;
    verify_storage_volume(&db, storage, "archive")?;
    let cands = db.select_move_candidates_range(&storage.id, Some(folder), None, None, None)?;
    if cands.is_empty() {
        drop(db);
        let final_state = job_session.finish_completed(None);
        return Ok(ArchiveEvictOutcome {
            removed: 0,
            freed_bytes: 0,
            stopped_by_control: matches!(
                final_state,
                None | Some(JobState::Paused | JobState::Cancelled)
            ),
        });
    }
    let arch_root_canon = std::fs::canonicalize(&storage.root).with_context(|| {
        format!(
            "failed to canonicalize archive storage root '{}' (Fail Closed)",
            storage.root.display()
        )
    })?;

    // Phase 1 (Pre-verification): verify EVERY file in the folder BEFORE deleting anything.
    // Never rely solely on catalog `is_backed_up`; confirm live backup readability, volume identity,
    // byte size, and full content hash match, AND confirm the archive file itself was not externally modified.
    // Acquire and persist Shared locks for every backup storage inspected during verification.
    let mut backup_locks: std::collections::HashMap<String, SafetyLockGuard> =
        std::collections::HashMap::new();
    let mut backup_vid_cache: std::collections::HashMap<String, Result<(), String>> =
        std::collections::HashMap::new();
    struct VerifiedEvictTarget {
        cand: wing_photovault_db::MoveCandidateRow,
        abs: PathBuf,
        algo: HashAlgorithm,
        verified_hash: String,
        verified_size: u64,
    }
    let mut verified_targets: Vec<VerifiedEvictTarget> = Vec::with_capacity(cands.len());

    let ctrl = job_session.poll_control_now();
    if ctrl != ControlRequest::None {
        drop(db);
        drop(backup_locks);
        let _ = job_session.finish_control(ctrl, Some("archive-evict stopped by control request"));
        return Ok(ArchiveEvictOutcome {
            removed: 0,
            freed_bytes: 0,
            stopped_by_control: true,
        });
    }

    for c in cands {
        let ctrl = job_session.poll_control();
        if ctrl != ControlRequest::None {
            drop(db);
            drop(backup_locks);
            let _ =
                job_session.finish_control(ctrl, Some("archive-evict stopped by control request"));
            return Ok(ArchiveEvictOutcome {
                removed: 0,
                freed_bytes: 0,
                stopped_by_control: true,
            });
        }
        if !c.is_backed_up {
            anyhow::bail!(
                "refusing to evict unbacked archive file '{}:{}' (Fail Closed)",
                storage.id,
                c.rel_path
            );
        }
        let Some(content_id) = c.content_id else {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}' without content_id (Fail Closed)",
                storage.id,
                c.rel_path
            );
        };
        let Some(expected_hash) = c.hash_hex.as_deref() else {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}' without recorded content hash (Fail Closed)",
                storage.id,
                c.rel_path
            );
        };
        let algo = parse_hash_algo_str(&c.hash_algo);
        let abs = safe_join_rel_path(&storage.root, &c.rel_path, false)
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let arch_meta = std::fs::metadata(&abs).with_context(|| {
            format!(
                "refusing to evict missing/unreadable archive file '{}:{}' (Fail Closed)",
                storage.id, c.rel_path
            )
        })?;
        if !arch_meta.is_file() {
            anyhow::bail!(
                "refusing to evict non-regular archive path '{}:{}' (Fail Closed)",
                storage.id,
                c.rel_path
            );
        }
        let arch_canon = std::fs::canonicalize(&abs).with_context(|| {
            format!(
                "failed to canonicalize archive file '{}:{}' before eviction (Fail Closed)",
                storage.id, c.rel_path
            )
        })?;
        let arch_hash = wing_photovault_core::hashing::hash_file(&abs, algo, false).with_context(
            || {
                format!(
                    "failed to hash archive file '{}:{}' before eviction (Fail Closed)",
                    storage.id, c.rel_path
                )
            },
        )?;
        if !arch_hash.hash_hex.eq_ignore_ascii_case(expected_hash) {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}': archive file was externally modified (catalog {}, disk {}); Fail Closed",
                storage.id,
                c.rel_path,
                &expected_hash[..expected_hash.len().min(12)],
                &arch_hash.hash_hex[..arch_hash.hash_hex.len().min(12)]
            );
        }

        let backup_copies = db.list_backup_copies_for_content(content_id)?;
        if backup_copies.is_empty() {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}': no present backup copies found in catalog (Fail Closed)",
                storage.id,
                c.rel_path
            );
        }

        let mut verified_backup = false;
        let mut failure_reasons: Vec<String> = Vec::new();
        for bk in &backup_copies {
            let Some(bk_st) = cfg
                .storages
                .iter()
                .find(|s| s.id == bk.storage_id && s.tier == StorageTier::Backup)
            else {
                failure_reasons.push(format!("{}: not configured as backup storage", bk.storage_id));
                continue;
            };
            if bk_st.id == storage.id {
                failure_reasons.push(format!("{}: same storage as archive", bk.storage_id));
                continue;
            }
            if !bk_st.root.is_dir() {
                failure_reasons.push(format!("{}: offline / root not accessible", bk.storage_id));
                continue;
            }
            match std::fs::canonicalize(&bk_st.root) {
                Ok(bk_root_canon) if bk_root_canon == arch_root_canon => {
                    failure_reasons.push(format!(
                        "{}: shares physical root with archive storage '{}'",
                        bk.storage_id, storage.id
                    ));
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    failure_reasons.push(format!(
                        "{}: failed to canonicalize backup root ({e})",
                        bk.storage_id
                    ));
                    continue;
                }
            }
            if !backup_locks.contains_key(&bk_st.id) {
                // Persist the backup storage BEFORE acquiring its lock so even a LockBusy Blocked
                // job retains it for `jobs resume` validation.
                if let Err(err) = job_session.record_resources(&[JobResourceSpec {
                    kind: ResourceKind::Storage,
                    id: bk_st.id.clone(),
                    mode: LockMode::Shared,
                }]) {
                    let msg = err.to_string();
                    drop(backup_locks);
                    drop(db);
                    job_session.finish_failed(Some(&msg), Some("JOB_LEDGER_ERROR"));
                    return Err(err);
                }
                let guard = match job_session.acquire_storage_lock(&bk_st.id, LockMode::Shared) {
                    Ok(g) => g,
                    Err(err) => {
                        let msg = err.to_string();
                        drop(backup_locks);
                        drop(db);
                        job_session.finish_blocked(Some(&msg), Some("LOCK_BUSY"));
                        return Err(err);
                    }
                };
                backup_locks.insert(bk_st.id.clone(), guard);
            }
            let vid_ok = backup_vid_cache
                .entry(bk_st.id.clone())
                .or_insert_with(|| {
                    verify_storage_volume(&db, bk_st, "backup").map_err(|e| format!("{}: {e}", bk_st.id))
                });
            if let Err(reason) = vid_ok {
                failure_reasons.push(reason.clone());
                continue;
            }

            let bk_abs = match safe_join_rel_path(&bk_st.root, &bk.rel_path, false) {
                Ok(p) => p,
                Err(e) => {
                    failure_reasons.push(format!("{}:{}: unsafe path ({e})", bk.storage_id, bk.rel_path));
                    continue;
                }
            };
            match std::fs::canonicalize(&bk_abs) {
                Ok(bk_canon) if bk_canon == arch_canon => {
                    failure_reasons.push(format!(
                        "{}:{}: resolves to the same physical file as archive source (self-copy cannot count as backup)",
                        bk.storage_id, bk.rel_path
                    ));
                    continue;
                }
                Ok(_) => {}
                Err(e) => {
                    failure_reasons.push(format!(
                        "{}:{}: missing or cannot canonicalize ({e})",
                        bk.storage_id, bk.rel_path
                    ));
                    continue;
                }
            }
            let bk_meta = match std::fs::metadata(&bk_abs) {
                Ok(m) if m.is_file() => m,
                Ok(_) => {
                    failure_reasons.push(format!("{}:{}: not a regular file", bk.storage_id, bk.rel_path));
                    continue;
                }
                Err(e) => {
                    failure_reasons.push(format!("{}:{}: missing or unreadable ({e})", bk.storage_id, bk.rel_path));
                    continue;
                }
            };
            if bk_meta.len() != arch_meta.len() {
                failure_reasons.push(format!(
                    "{}:{}: size mismatch (archive={}, backup={})",
                    bk.storage_id,
                    bk.rel_path,
                    arch_meta.len(),
                    bk_meta.len()
                ));
                continue;
            }
            match wing_photovault_core::hashing::hash_file(&bk_abs, algo, false) {
                Ok(bk_hash) if bk_hash.hash_hex.eq_ignore_ascii_case(&arch_hash.hash_hex) => {
                    verified_backup = true;
                    break;
                }
                Ok(bk_hash) => {
                    failure_reasons.push(format!(
                        "{}:{}: hash mismatch/corrupted (expected {}, got {})",
                        bk.storage_id,
                        bk.rel_path,
                        &arch_hash.hash_hex[..arch_hash.hash_hex.len().min(12)],
                        &bk_hash.hash_hex[..bk_hash.hash_hex.len().min(12)]
                    ));
                }
                Err(e) => {
                    failure_reasons.push(format!("{}:{}: hash read failed ({e})", bk.storage_id, bk.rel_path));
                }
            }
        }

        if !verified_backup {
            anyhow::bail!(
                "refusing to evict archive file '{}:{}': no live, verified backup copy available ({}); Fail Closed",
                storage.id,
                c.rel_path,
                failure_reasons.join("; ")
            );
        }

        verified_targets.push(VerifiedEvictTarget {
            cand: c,
            abs,
            algo,
            verified_hash: arch_hash.hash_hex,
            verified_size: arch_meta.len(),
        });
    }

    // Phase 2 (Execution): all files in the folder have verified healthy backups; proceed with journaled removal.
    let mut removed = 0usize;
    let mut freed_bytes = 0u64;
    for t in verified_targets {
        let ctrl = job_session.poll_control_now();
        if ctrl != ControlRequest::None {
            drop(db);
            drop(backup_locks);
            let _ =
                job_session.finish_control(ctrl, Some("archive-evict stopped by control request"));
            return Ok(ArchiveEvictOutcome {
                removed,
                freed_bytes,
                stopped_by_control: true,
            });
        }
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::ArchiveEvict,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: t.cand.asset_id,
            file_id: Some(t.cand.file_id),
            src_storage_id: Some(storage.id.clone()),
            src_rel_path: Some(t.cand.rel_path.clone()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: Some(t.cand.hash_algo.clone()),
            expected_hash: Some(t.verified_hash.clone()),
            actual_hash: None,
            byte_size: Some(t.verified_size as i64),
            error_message: None,
        })?;

        // Re-verify archive file immediately before removal to guard against concurrent external edits
        let recheck = wing_photovault_core::hashing::hash_file(&t.abs, t.algo, false);
        match recheck {
            Ok(h) if h.hash_hex.eq_ignore_ascii_case(&t.verified_hash) => {}
            Ok(h) => {
                let msg = format!(
                    "archive file changed between pre-check and deletion ({} -> {}); keeping file (Fail Closed)",
                    &t.verified_hash[..t.verified_hash.len().min(12)],
                    &h.hash_hex[..h.hash_hex.len().min(12)]
                );
                let _ = db.update_journal_state(jid, JournalState::Failed, Some(&h.hash_hex), Some(&msg));
                anyhow::bail!("{msg}");
            }
            Err(e) => {
                let msg = format!(
                    "failed to re-verify archive file {} before deletion: {e}",
                    t.abs.display()
                );
                let _ = db.update_journal_state(jid, JournalState::Failed, None, Some(&msg));
                anyhow::bail!("{msg}");
            }
        }

        std::fs::remove_file(&t.abs)
            .with_context(|| format!("failed to remove evicted archive file {}", t.abs.display()))?;
        prune_empty_parent_dirs(&t.abs, &storage.root);
        db.commit_deleted_file(t.cand.file_id, jid)?;
        removed += 1;
        freed_bytes = freed_bytes.saturating_add(t.verified_size);
    }
    drop(db);
    drop(backup_locks);
    let final_state = job_session.finish_completed(None);
    Ok(ArchiveEvictOutcome {
        removed,
        freed_bytes,
        stopped_by_control: matches!(
            final_state,
            None | Some(JobState::Paused | JobState::Cancelled)
        ),
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SourcePreDeleteCheck {
    Match,
    Modified { actual_hash: String, reason: String },
    Error(String),
}

pub(crate) fn verify_source_before_delete(
    src_abs: &Path,
    dst_abs: &Path,
    algo: HashAlgorithm,
    verified_dst_hash: &str,
) -> SourcePreDeleteCheck {
    if let (Ok(cs), Ok(cd)) = (std::fs::canonicalize(src_abs), std::fs::canonicalize(dst_abs)) {
        if cs == cd {
            return SourcePreDeleteCheck::Modified {
                actual_hash: verified_dst_hash.to_string(),
                reason: "source and destination resolve to the same physical file (refusing source removal)".into(),
            };
        }
    }
    match std::fs::metadata(src_abs) {
        Ok(m) if m.is_file() => {}
        Ok(_) => {
            return SourcePreDeleteCheck::Error(format!(
                "source path is no longer a regular file before deletion: {}",
                src_abs.display()
            ));
        }
        Err(err) => {
            return SourcePreDeleteCheck::Error(format!(
                "failed to stat source before deletion {}: {err}",
                src_abs.display()
            ));
        }
    }
    let hashed = match wing_photovault_core::hashing::hash_file(src_abs, algo, false) {
        Ok(h) => h,
        Err(err) => {
            return SourcePreDeleteCheck::Error(format!(
                "failed to re-hash source before deletion {}: {err}",
                src_abs.display()
            ));
        }
    };
    if !hashed.hash_hex.eq_ignore_ascii_case(verified_dst_hash) {
        return SourcePreDeleteCheck::Modified {
            actual_hash: hashed.hash_hex.clone(),
            reason: format!(
                "source file changed after copy/verification (verified {}, current {}); keeping source (Fail Closed)",
                &verified_dst_hash[..verified_dst_hash.len().min(12)],
                &hashed.hash_hex[..hashed.hash_hex.len().min(12)]
            ),
        };
    }
    SourcePreDeleteCheck::Match
}
