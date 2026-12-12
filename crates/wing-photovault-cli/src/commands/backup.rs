use crate::cli::*;
use crate::common::*;
use crate::{parse_tier_keyword, select_writable_storages_for_tier};
use crate::ui;
use crate::ux;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{
    safe_join_rel_path, verified_copy_file, CopyStatus,
    VerifiedCopyResult,
};
use wing_photovault_core::model::{
    current_host_os, BackupMode, FileRole, StorageStatus, StorageTier,
};
use wing_photovault_core::platform::available_disk_bytes;
use wing_photovault_core::volume::verify_volume_identity;
use wing_photovault_db::{
    Database, JournalEntryInput, ScanRunSummary, UpsertFileInput,
};

pub(crate) struct SyncBackupOpts<'a> {
    pub(crate) dst_storage_id: &'a str,
    pub(crate) from_storage_id: Option<&'a str>,
    pub(crate) from_path_prefix: Option<&'a str>,
    pub(crate) path_contains: Option<&'a str>,
    pub(crate) path_regex: Option<&'a str>,
    pub(crate) include_sidecars: bool,
    pub(crate) skip_exported: bool,
    pub(crate) limit: Option<usize>,
    pub(crate) cooldown_every: usize,
    pub(crate) cooldown_secs: u64,
    pub(crate) dry_run: bool,
    pub(crate) quiet: bool,
    pub(crate) emit_output: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncBackupItemResult {
    pub(crate) src_storage_id: String,
    pub(crate) rel_path: String,
    pub(crate) byte_size: u64,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncBackupReport {
    pub(crate) dry_run: bool,
    pub(crate) dst_storage_id: String,
    pub(crate) dst_failure_domain: String,
    pub(crate) candidates: u64,
    pub(crate) copied: u64,
    pub(crate) would_copy: u64,
    pub(crate) skipped_identical: u64,
    pub(crate) skipped_source_offline: u64,
    pub(crate) conflicts: u64,
    pub(crate) errors: u64,
    pub(crate) bytes_copied: u64,
    #[serde(default)]
    pub(crate) stopped_min_free_gb: bool,
    #[serde(default)]
    pub(crate) skipped_min_free_gb: u64,
    pub(crate) elapsed_ms: u128,
    pub(crate) items: Vec<SyncBackupItemResult>,
}

pub(crate) fn cmd_sync_backup(
    config_path: &Path,
    opts: SyncBackupOpts<'_>,
    format: OutputFormat,
) -> Result<SyncBackupReport> {
    let started = Instant::now();
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let Some(dst_storage) = cfg.storages.iter().find(|s| s.id == opts.dst_storage_id) else {
        anyhow::bail!(
            "destination storage '{}' is not configured in {}",
            opts.dst_storage_id,
            config_path.display()
        );
    };

    // Core Safety Invariant (Fail Closed):
    // Only allow `backup` into a writable, non-sealed Managed Backup storage (NEVER external/read_only/sealed!).
    if dst_storage.tier != StorageTier::Backup
        || dst_storage.backup_mode != BackupMode::Managed
        || !dst_storage.allows_backup_write()
    {
        if dst_storage.sealed {
            anyhow::bail!(
                "refusing to backup into sealed storage '{}': `sealed = true` freezes new writes (keep for coverage & `--restore`)",
                dst_storage.id
            );
        }
        anyhow::bail!(
            "refusing to backup into '{}' (tier={}, backup_mode={}, access_mode={}): destination must be a Managed Backup (tier='backup', backup_mode='managed', access_mode='managed')",
            dst_storage.id,
            dst_storage.tier,
            dst_storage.backup_mode,
            dst_storage.access_mode
        );
    }
    if !dst_storage.root.is_dir() {
        anyhow::bail!(
            "destination backup storage '{}' root is offline/inaccessible: {}",
            dst_storage.id,
            dst_storage.root.display()
        );
    }

    let mut db = if opts.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let expected_vid = dst_storage
        .volume_id
        .clone()
        .or_else(|| db.get_storage_volume_id(&dst_storage.id).ok().flatten());
    if !verify_volume_identity(&dst_storage.root, expected_vid.as_deref()).is_ok() {
        anyhow::bail!(
            "destination backup storage '{}' failed .wing-volume-id check (Fail Closed)",
            dst_storage.id
        );
    }

    if !opts.dry_run {
        db.upsert_storage(dst_storage, &cfg.host.id, StorageStatus::Online)?;
    }

    let dst_domain = dst_storage.effective_backup_domain().to_string();

    let candidates = db.select_sync_backup_candidates_filtered(
        &dst_storage.id,
        &dst_domain,
        opts.from_storage_id,
        opts.from_path_prefix,
        opts.path_contains,
        opts.path_regex,
        opts.include_sidecars,
        opts.skip_exported,
        opts.limit,
    )?;

    // Enforce `min_free_gb` guard (Fail Closed if free space cannot be queried when configured).
    let free_budget_bytes: Option<u64> = if let Some(min_gb) = dst_storage.min_free_gb {
        let min_bytes = min_gb.saturating_mul(1024 * 1024 * 1024);
        let avail = available_disk_bytes(&dst_storage.root).ok_or_else(|| {
            anyhow::anyhow!(
                "unable to determine available free space on '{}' ({}) to enforce min_free_gb={} GB (Fail Closed)",
                dst_storage.id,
                dst_storage.root.display(),
                min_gb
            )
        })?;
        Some(avail.saturating_sub(min_bytes))
    } else {
        None
    };

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();

    let total = candidates.len() as u64;
    let pb = if opts.quiet || total == 0 {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::stderr());
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] backup {pos}/{len} ({percent}%) {msg} ETA {eta}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let op_group_id = format!("backup-{}", chrono::Utc::now().timestamp_millis());
    let mut report = SyncBackupReport {
        dry_run: opts.dry_run,
        dst_storage_id: dst_storage.id.clone(),
        dst_failure_domain: dst_domain,
        candidates: total,
        copied: 0,
        would_copy: 0,
        skipped_identical: 0,
        skipped_source_offline: 0,
        conflicts: 0,
        errors: 0,
        bytes_copied: 0,
        stopped_min_free_gb: false,
        skipped_min_free_gb: 0,
        elapsed_ms: 0,
        items: Vec::new(),
    };

    struct SyncTask {
        cand: wing_photovault_db::SyncBackupCandidateRow,
        src_abs: PathBuf,
        dst_abs: PathBuf,
    }

    let mut tasks: Vec<SyncTask> = Vec::with_capacity(candidates.len());
    let mut planned_new_bytes: u64 = 0;
    for cand in candidates {
        let Some(src_st) = storage_map.get(cand.src_storage_id.as_str()) else {
            report.skipped_source_offline += 1;
            pb.inc(1);
            continue;
        };
        if !src_st.root.is_dir() {
            report.skipped_source_offline += 1;
            pb.inc(1);
            continue;
        }
        let src_abs = match safe_join_rel_path(&src_st.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(SyncBackupItemResult {
                    src_storage_id: cand.src_storage_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                pb.inc(1);
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_storage.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(SyncBackupItemResult {
                    src_storage_id: cand.src_storage_id,
                    rel_path: cand.rel_path,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                pb.inc(1);
                continue;
            }
        };
        if let Some(budget) = free_budget_bytes {
            if !dst_abs.exists() && planned_new_bytes.saturating_add(cand.byte_size) > budget {
                report.stopped_min_free_gb = true;
                report.skipped_min_free_gb += 1;
                pb.inc(1);
                continue;
            }
            if !dst_abs.exists() {
                planned_new_bytes = planned_new_bytes.saturating_add(cand.byte_size);
            }
        }
        tasks.push(SyncTask {
            cand,
            src_abs,
            dst_abs,
        });
    }

    let workers = if opts.dry_run || (opts.cooldown_every > 0 && opts.cooldown_secs > 0) {
        1
    } else {
        cfg.performance.workers_for_storage(dst_storage).max(1)
    };
    let flush_batch_size = cfg.performance.db_batch_size.clamp(1, 100);
    let scan_run_id = if !opts.dry_run && !tasks.is_empty() {
        Some(db.start_scan_run(&dst_storage.id, "sync-backup")?)
    } else {
        None
    };

    let mut pending_db_inputs: Vec<UpsertFileInput> = Vec::with_capacity(flush_batch_size);
    let mut pending_journals: Vec<JournalEntryInput> = Vec::with_capacity(flush_batch_size);
    let mut total_db_added: u64 = 0;
    let mut total_db_updated: u64 = 0;
    let mut since_cooldown = 0usize;
    let copy_started = Instant::now();

    let flush_batches = |db: &mut Database,
                         scan_run_id: Option<i64>,
                         pending_journals: &mut Vec<JournalEntryInput>,
                         pending_db_inputs: &mut Vec<UpsertFileInput>,
                         total_db_added: &mut u64,
                         total_db_updated: &mut u64|
     -> Result<()> {
        if !pending_journals.is_empty() {
            db.insert_journal_entries_batch(pending_journals)?;
            pending_journals.clear();
        }
        if let Some(rid) = scan_run_id {
            if !pending_db_inputs.is_empty() {
                let (a, u) = db.upsert_scanned_batch(pending_db_inputs, rid)?;
                *total_db_added += a;
                *total_db_updated += u;
                pending_db_inputs.clear();
            }
        }
        Ok(())
    };

    let (tx, rx) = mpsc::sync_channel::<(SyncTask, VerifiedCopyResult)>(workers * 4);
    let task_queue = Mutex::new(std::collections::VecDeque::from(tasks));
    let dry_run_flag = opts.dry_run;

    let scope_res: Result<()> = thread::scope(|s| {
        for _ in 0..workers {
            let tx_w = tx.clone();
            let q_ref = &task_queue;
            s.spawn(move || loop {
                let next_task = {
                    let mut guard = q_ref.lock().unwrap();
                    guard.pop_front()
                };
                let Some(task) = next_task else {
                    break;
                };
                let copy_res = verified_copy_file(
                    &task.src_abs,
                    &task.dst_abs,
                    task.cand.hash_algo,
                    Some(&task.cand.hash_hex),
                    dry_run_flag,
                );
                if tx_w.send((task, copy_res)).is_err() {
                    break;
                }
            });
        }
        drop(tx);

        for (task, copy_res) in rx {
            let cand = task.cand;
            pb.inc(1);
            match copy_res.status {
                CopyStatus::WouldCopy => {
                    report.would_copy += 1;
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "would_copy".into(),
                        detail: None,
                    });
                }
                CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                    let is_copied = copy_res.status == CopyStatus::Copied;
                    if is_copied {
                        report.copied += 1;
                        report.bytes_copied += copy_res.byte_size;
                    } else {
                        report.skipped_identical += 1;
                    }
                    if !opts.dry_run {
                        pending_journals.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "backup".to_string(),
                            state: "committed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: cand.asset_id,
                            file_id: Some(cand.file_id),
                            src_storage_id: Some(cand.src_storage_id.clone()),
                            src_rel_path: Some(cand.rel_path.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(cand.rel_path.clone()),
                            expected_algo: Some(cand.hash_algo.as_str().to_string()),
                            expected_hash: Some(cand.hash_hex.clone()),
                            actual_hash: Some(cand.hash_hex.clone()),
                            byte_size: Some(cand.byte_size as i64),
                            error_message: None,
                        });
                        let dst_role = if cand.role == "sidecar" {
                            FileRole::Sidecar
                        } else {
                            FileRole::Backup
                        };
                        pending_db_inputs.push(UpsertFileInput {
                            storage_id: dst_storage.id.clone(),
                            rel_path: cand.rel_path.clone(),
                            file_name: cand.file_name,
                            file_stem: cand.file_stem,
                            ext: cand.ext,
                            byte_size: cand.byte_size,
                            mtime_ns: cand.mtime_ns,
                            ctime_ns: cand.ctime_ns,
                            media_kind: cand.media_kind,
                            format: cand.format,
                            role: dst_role,
                            hash_algo: cand.hash_algo,
                            hash_hex: cand.hash_hex,
                            partial_hash: cand.partial_hash,
                            metadata: None,
                        });
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: if is_copied {
                            "copied".into()
                        } else {
                            "skipped_identical".into()
                        },
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::ConflictDifferentContent => {
                    report.conflicts += 1;
                    if !opts.dry_run {
                        pending_journals.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "backup".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: cand.asset_id,
                            file_id: Some(cand.file_id),
                            src_storage_id: Some(cand.src_storage_id.clone()),
                            src_rel_path: Some(cand.rel_path.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(cand.rel_path.clone()),
                            expected_algo: Some(cand.hash_algo.as_str().to_string()),
                            expected_hash: Some(cand.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(cand.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "conflict".into(),
                        detail: copy_res.detail,
                    });
                }
                CopyStatus::MissingSource | CopyStatus::Failed => {
                    report.errors += 1;
                    if !opts.dry_run {
                        pending_journals.push(JournalEntryInput {
                            op_group_id: op_group_id.clone(),
                            op_type: "backup".to_string(),
                            state: "failed".to_string(),
                            host_id: Some(cfg.host.id.clone()),
                            asset_id: cand.asset_id,
                            file_id: Some(cand.file_id),
                            src_storage_id: Some(cand.src_storage_id.clone()),
                            src_rel_path: Some(cand.rel_path.clone()),
                            dst_storage_id: Some(dst_storage.id.clone()),
                            dst_rel_path: Some(cand.rel_path.clone()),
                            expected_algo: Some(cand.hash_algo.as_str().to_string()),
                            expected_hash: Some(cand.hash_hex.clone()),
                            actual_hash: None,
                            byte_size: Some(cand.byte_size as i64),
                            error_message: copy_res.detail.clone(),
                        });
                    }
                    report.items.push(SyncBackupItemResult {
                        src_storage_id: cand.src_storage_id,
                        rel_path: cand.rel_path,
                        byte_size: cand.byte_size,
                        status: "error".into(),
                        detail: copy_res.detail,
                    });
                }
            }

            if pending_db_inputs.len() >= flush_batch_size
                || pending_journals.len() >= flush_batch_size
            {
                flush_batches(
                    &mut db,
                    scan_run_id,
                    &mut pending_journals,
                    &mut pending_db_inputs,
                    &mut total_db_added,
                    &mut total_db_updated,
                )?;
            }

            let elapsed_s = copy_started.elapsed().as_secs_f64();
            let mbps = if elapsed_s > 0.05 && report.bytes_copied > 0 {
                (report.bytes_copied as f64 / (1024.0 * 1024.0)) / elapsed_s
            } else {
                0.0
            };
            pb.set_message(format!(
                "copied={} ({}, {:.1} MB/s)",
                report.copied + report.would_copy,
                human_bytes(report.bytes_copied),
                mbps
            ));

            since_cooldown += 1;
            if opts.cooldown_every > 0
                && opts.cooldown_secs > 0
                && since_cooldown >= opts.cooldown_every
            {
                thread::sleep(Duration::from_secs(opts.cooldown_secs));
                since_cooldown = 0;
            }
        }
        Ok(())
    });
    pb.finish_and_clear();
    scope_res?;

    if !opts.dry_run {
        flush_batches(
            &mut db,
            scan_run_id,
            &mut pending_journals,
            &mut pending_db_inputs,
            &mut total_db_added,
            &mut total_db_updated,
        )?;
        if let Some(rid) = scan_run_id {
            let _ = db.link_sidecar_files(&dst_storage.id)?;
            db.finish_scan_run(
                &ScanRunSummary {
                    scan_run_id: rid,
                    storage_id: dst_storage.id.clone(),
                    mode: "sync-backup".to_string(),
                    status: "completed".to_string(),
                    files_scanned: report.candidates,
                    files_added: total_db_added,
                    files_updated: total_db_updated,
                    files_skipped: report.skipped_identical + report.skipped_source_offline,
                    files_missing: 0,
                    bytes_hashed: report.bytes_copied,
                    error_count: report.errors + report.conflicts,
                    raw_jpeg_merged: 0,
                },
                None,
            )?;
            if total_db_added + total_db_updated > 0 {
                refresh_summaries_with_spinner(&db, opts.quiet);
            }
        }
    }

    report.elapsed_ms = started.elapsed().as_millis();

    if opts.emit_output {
        match format {
            OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
            OutputFormat::Jsonl => {
                for item in &report.items {
                    println!("{}", serde_json::to_string(item)?);
                }
            }
            OutputFormat::Text => {
                let mut pager = ui::Pager::new();
                let prefix = if report.dry_run {
                    format!("{} ", ui::badge("dry-run"))
                } else {
                    String::new()
                };
                let secs = (report.elapsed_ms as f64 / 1000.0).max(0.001);
                let avg_mbps = (report.bytes_copied as f64 / (1024.0 * 1024.0)) / secs;
                pager.line(format!(
                    "{prefix}{} -> [{}] {}",
                    ui::header("Backup"),
                    ui::path(&report.dst_storage_id),
                    ui::dim(&format!(
                        "(domain={}, {:.2}s, {:.1} MB/s, {})",
                        report.dst_failure_domain,
                        report.elapsed_ms as f64 / 1000.0,
                        avg_mbps,
                        human_bytes(report.bytes_copied)
                    ))
                ))?;
                pager.line(ui::dim(&format!(
                    "  candidates={}  copied={}  would_copy={}  skipped={}  offline={}  conflicts={}  errors={}",
                    report.candidates,
                    report.copied,
                    report.would_copy,
                    report.skipped_identical,
                    report.skipped_source_offline,
                    report.conflicts,
                    report.errors,
                )))?;
                let issues: Vec<&SyncBackupItemResult> = report
                    .items
                    .iter()
                    .filter(|i| i.status == "conflict" || i.status == "error")
                    .collect();
                if !issues.is_empty() {
                    pager.line(ui::err(&format!("Conflicts / Errors ({}):", issues.len())))?;
                    for item in &issues {
                        if !pager.line(format!(
                            "  - {} {}",
                            ui::badge(&item.status),
                            ui::path(&fmt_vault_path(&item.src_storage_id, &item.rel_path)),
                        ))? {
                            break;
                        }
                        if !pager.line(ui::dim(&format!("      -> {}", report.dst_storage_id)))? {
                            break;
                        }
                        if let Some(d) = item.detail.as_deref() {
                            if let Some((reason, diff)) = d.split_once(" | ") {
                                if !pager.line(ui::err(&format!("      reason: {reason}")))? {
                                    break;
                                }
                                if let Some((src_info, dst_info)) = diff.split_once(" vs ") {
                                    if !pager.line(ui::dim(&format!(
                                        "      src   : {}",
                                        src_info.trim_start_matches("src=")
                                    )))? {
                                        break;
                                    }
                                    if !pager.line(ui::dim(&format!(
                                        "      dst   : {}",
                                        dst_info.trim_start_matches("dst=")
                                    )))? {
                                        break;
                                    }
                                } else if !pager.line(ui::dim(&format!("      detail: {diff}")))? {
                                    break;
                                }
                            } else if !pager.line(ui::dim(&format!("      detail: {d}")))? {
                                break;
                            }
                        }
                    }
                }
                let others: Vec<&SyncBackupItemResult> = report
                    .items
                    .iter()
                    .filter(|i| i.status != "conflict" && i.status != "error")
                    .collect();
                for item in others.iter().take(30) {
                    if !pager.line(format!(
                        "  - {} {}",
                        ui::badge_padded(&item.status, 17),
                        ui::path(&fmt_vault_path(&item.src_storage_id, &item.rel_path)),
                    ))? {
                        break;
                    }
                    let detail = item
                        .detail
                        .as_deref()
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default();
                    if !pager.line(ui::dim(&format!(
                        "      -> {}{}",
                        report.dst_storage_id, detail
                    )))? {
                        break;
                    }
                }
                if others.len() > 30 {
                    pager.line(ui::dim(&format!(
                        "  ... and {} more item(s)",
                        others.len() - 30
                    )))?;
                }
            }
        }
    }
    Ok(report)
}

#[derive(Debug, Serialize)]
pub(crate) struct BackupCommandReport {
    pub(crate) dry_run: bool,
    pub(crate) targets: Vec<SyncBackupReport>,
}

pub(crate) fn cmd_backup(
    config_path: &Path,
    args: &BackupArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if let Some(restore_spec) = args.restore.as_deref() {
        return cmd_backup_restore(config_path, restore_spec, args, quiet, format);
    }

    let (resolved_from, resolved_prefix) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;
    let to_filter = args.to.as_deref();
    let from_filter = resolved_from.as_deref();
    let from_path_prefix = resolved_prefix.as_deref();
    let include_sidecars = !args.no_sidecars;
    let limit = (args.limit > 0).then_some(args.limit);

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;

    if let Some(t) = to_filter {
        if let Some(st) = cfg.storages.iter().find(|s| s.id == t) {
            if st.sealed {
                anyhow::bail!(
                    "指定されたバックアップ先 '{}' は `sealed = true` で新規書き込み凍結中です（既存データ参照や `--restore` 元としてのみ有効）",
                    st.id
                );
            }
        }
    }

    let managed_backups: Vec<&StorageConfig> = cfg
        .storages
        .iter()
        .filter(|s| {
            s.tier == StorageTier::Backup
                && s.backup_mode == BackupMode::Managed
                && s.allows_backup_write()
                && to_filter.map(|t| s.id == t).unwrap_or(true)
        })
        .collect();

    if managed_backups.is_empty() {
        if let Some(t) = to_filter {
            anyhow::bail!(
                "指定されたバックアップ先 '{}' は書き込み可能な Managed Backup として設定されていません（wingpv setup で確認してください）",
                t
            );
        }
        anyhow::bail!(
            "書き込み可能な（非 sealed）Managed Backup ストレージが設定されていません（wingpv setup でバックアップ先を登録してください）"
        );
    }

    let mut online_targets: Vec<&StorageConfig> = Vec::new();
    for st in managed_backups {
        if st.root.is_dir() {
            online_targets.push(st);
        } else {
            eprintln!(
                "スキップ: バックアップ先 '{}' はオフラインのためスキップします ({})",
                st.id,
                st.root.display()
            );
        }
    }
    if online_targets.is_empty() {
        anyhow::bail!("オンラインの Managed Backup ストレージが見つかりません。NAS や外付け HDD の接続を確認してください。");
    }

    // Group online writable Managed Backups by `backup_domain` (ordered by priority DESC within each domain)
    // so sharded multi-NAS backup lines write to one active shard at a time and automatically spill over
    // to the next shard in the same `backup_domain` when `min_free_gb` is reached.
    let mut domain_order: Vec<String> = Vec::new();
    let mut by_domain: std::collections::HashMap<String, Vec<&StorageConfig>> =
        std::collections::HashMap::new();
    for st in online_targets {
        let dom = st.effective_backup_domain().to_string();
        if !by_domain.contains_key(&dom) {
            domain_order.push(dom.clone());
        }
        by_domain.entry(dom).or_default().push(st);
    }
    for list in by_domain.values_mut() {
        list.sort_by_key(|a| std::cmp::Reverse(a.effective_priority()));
    }

    // Non-destructive append-only backup: run directly (preview only when `-n/--dry-run` is specified)
    let _ = args.yes;
    let emit_per_target = !matches!(format, OutputFormat::Json);
    let mut reports: Vec<SyncBackupReport> = Vec::new();
    for dom in &domain_order {
        let shards = &by_domain[dom];
        for (idx, st) in shards.iter().enumerate() {
            if matches!(format, OutputFormat::Text) {
                if args.dry_run {
                    println!("=== バックアップ予定プレビュー -> [{}] (domain={}) ===", st.id, dom);
                } else {
                    println!("=== バックアップ実行 -> [{}] (domain={}) ===", st.id, dom);
                }
            }
            let rep = cmd_sync_backup(
                config_path,
                SyncBackupOpts {
                    dst_storage_id: &st.id,
                    from_storage_id: from_filter,
                    from_path_prefix,
                    path_contains: args.path_contains.as_deref(),
                    path_regex: args.path_regex.as_deref(),
                    include_sidecars,
                    skip_exported: args.skip_exported,
                    limit,
                    cooldown_every: args.cooldown_every,
                    cooldown_secs: args.cooldown_secs,
                    dry_run: args.dry_run,
                    quiet,
                    emit_output: emit_per_target,
                },
                format,
            )?;
            let hit_min_free = rep.stopped_min_free_gb;
            let remaining_skipped = rep.skipped_min_free_gb;
            reports.push(rep);
            if !hit_min_free {
                break;
            }
            if idx + 1 < shards.len() {
                eprintln!(
                    "通知: '{}' が min_free_gb 下限に到達したため、同一 backup_domain '{}' 内の次ストレージ '{}' へ自動切替します（残り {} 件）",
                    st.id,
                    dom,
                    shards[idx + 1].id,
                    remaining_skipped
                );
            } else {
                eprintln!(
                    "警告: backup_domain '{}' 内の全ストレージが min_free_gb 下限に到達したため安全停止しました（未同期 {} 件）。新しい NAS を追加するか設定を確認してください。",
                    dom,
                    remaining_skipped
                );
            }
        }
    }

    if matches!(format, OutputFormat::Json) {
        let out = BackupCommandReport {
            dry_run: args.dry_run,
            targets: reports,
        };
        println!("{}", serde_json::to_string_pretty(&out)?);
    }

    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BackupRestoreItemResult {
    pub(crate) rel_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) asset_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) restored_file_id: Option<i64>,
    pub(crate) byte_size: u64,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BackupRestoreReport {
    pub(crate) dry_run: bool,
    pub(crate) backup_storage_id: String,
    pub(crate) dst_storage_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path_prefix: Option<String>,
    pub(crate) candidates: usize,
    pub(crate) restored: usize,
    pub(crate) would_restore: usize,
    pub(crate) skipped_identical: usize,
    pub(crate) conflicts: usize,
    pub(crate) errors: usize,
    pub(crate) bytes_restored: u64,
    pub(crate) items: Vec<BackupRestoreItemResult>,
}

pub(crate) fn cmd_backup_restore(
    config_path: &Path,
    restore_spec: &str,
    args: &BackupArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let from_date = args
        .since
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_from)
        .transpose()?;
    let to_date = args
        .until
        .as_deref()
        .or(args.date.as_deref())
        .map(normalize_cli_date_to)
        .transpose()?;
    validate_cli_date_range(from_date.as_deref(), to_date.as_deref())?;

    let dst_raw = args.to.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "`backup --restore` requires `--to <DST_STORAGE|hot|warm|archive>` to specify the destination storage or tier"
        )
    })?;

    let limit = (args.limit > 0).then_some(args.limit);

    // Resolve backup source: explicit `<BACKUP[:path]>` or `"auto"` (selects highest-priority online backup with matches).
    let (backup_st, path_prefix, candidates) = if restore_spec.eq_ignore_ascii_case("auto") {
        if from_date.is_none()
            && to_date.is_none()
            && args.path_contains.is_none()
            && args.path_regex.is_none()
        {
            anyhow::bail!(
                "`--restore` without `<BACKUP[:path]>` requires `--date`, `--since`, `--until`, `--path`, or `--path-regex` (Fail Closed)"
            );
        }
        let mut online_backups: Vec<&StorageConfig> = cfg
            .storages
            .iter()
            .filter(|s| {
                (s.tier == StorageTier::Backup || s.backup_mode != BackupMode::None)
                    && s.root.is_dir()
            })
            .collect();
        online_backups.sort_by(|a, b| {
            let a_managed = usize::from(a.backup_mode == BackupMode::Managed);
            let b_managed = usize::from(b.backup_mode == BackupMode::Managed);
            b.effective_priority()
                .cmp(&a.effective_priority())
                .then_with(|| b_managed.cmp(&a_managed))
                .then_with(|| a.id.cmp(&b.id))
        });
        if online_backups.is_empty() {
            anyhow::bail!("no online backup storage available for `--restore` (Fail Closed)");
        }
        let db_ro = Database::open_read_only(&cfg.general.db_path)?;
        let mut found: Option<(&StorageConfig, Vec<wing_photovault_db::SyncBackupCandidateRow>)> =
            None;
        for b in online_backups {
            let cands = db_ro.select_backup_restore_candidates_filtered(
                &b.id,
                None,
                args.path_contains.as_deref(),
                args.path_regex.as_deref(),
                from_date.as_deref(),
                to_date.as_deref(),
                !args.no_sidecars,
                limit,
            )?;
            if !cands.is_empty() {
                found = Some((b, cands));
                break;
            }
        }
        let Some((b, cands)) = found else {
            anyhow::bail!("no matching files found on any online backup storage for the given filter");
        };
        (b, None, cands)
    } else {
        let (backup_id_opt, path_prefix) =
            resolve_storage_and_path_target(config_path, Some(restore_spec), None, None)?;
        let backup_id = backup_id_opt.ok_or_else(|| {
            anyhow::anyhow!(
                "`--restore` requires `<BACKUP_STORAGE>` or `<BACKUP_STORAGE>:<path>` (got `{restore_spec}`)"
            )
        })?;
        let backup_st = cfg
            .storages
            .iter()
            .find(|s| s.id == backup_id)
            .ok_or_else(|| anyhow::anyhow!("backup storage '{backup_id}' is not configured"))?;
        if !backup_st.root.is_dir() {
            anyhow::bail!(
                "backup storage '{}' is offline/inaccessible: {}",
                backup_st.id,
                backup_st.root.display()
            );
        }
        let db_ro = Database::open_read_only(&cfg.general.db_path)?;
        let cands = db_ro.select_backup_restore_candidates_filtered(
            &backup_st.id,
            path_prefix.as_deref(),
            args.path_contains.as_deref(),
            args.path_regex.as_deref(),
            from_date.as_deref(),
            to_date.as_deref(),
            !args.no_sidecars,
            limit,
        )?;
        (backup_st, path_prefix, cands)
    };

    // Resolve destination: explicit storage ID or tier (`hot` / `warm` / `archive`).
    let dst_st: &StorageConfig = if let Some(st) = cfg.storages.iter().find(|s| s.id == dst_raw) {
        st
    } else if let Some(dst_tier) = parse_tier_keyword(dst_raw) {
        let dst_cands = select_writable_storages_for_tier(&cfg, dst_tier, Some(&backup_st.id));
        if dst_cands.is_empty() {
            anyhow::bail!(
                "no online, unsealed, writable destination storage available in tier '{}' (Fail Closed)",
                dst_tier
            );
        }
        let needed_bytes: u64 = candidates.iter().map(|c| c.byte_size).sum();
        dst_cands
            .iter()
            .find(|(_, free)| *free >= needed_bytes)
            .or_else(|| dst_cands.iter().max_by_key(|(_, free)| *free))
            .map(|(st, _)| *st)
            .unwrap()
    } else {
        anyhow::bail!(
            "destination '{}' is neither a configured storage ID nor a tier (`hot`, `warm`, `archive`)",
            dst_raw
        );
    };

    if backup_st.id == dst_st.id {
        anyhow::bail!("restore source and destination storage cannot be the same (`{}`)", backup_st.id);
    }
    if !dst_st.allows_mutation() || dst_st.tier == StorageTier::Backup {
        anyhow::bail!(
            "refusing to restore into protected/backup storage '{}' (tier={}, access_mode={}, backup_mode={})",
            dst_st.id,
            dst_st.tier,
            dst_st.access_mode,
            dst_st.backup_mode
        );
    }
    if !dst_st.root.is_dir() {
        anyhow::bail!(
            "destination storage '{}' is offline/inaccessible: {}",
            dst_st.id,
            dst_st.root.display()
        );
    }

    let mut db = if args.dry_run {
        Database::open_read_only(&cfg.general.db_path)?
    } else {
        let db = Database::open(&cfg.general.db_path)?;
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    for st in [backup_st, dst_st] {
        let expected_vid = st
            .volume_id
            .clone()
            .or_else(|| db.get_storage_volume_id(&st.id).ok().flatten());
        if !verify_volume_identity(&st.root, expected_vid.as_deref()).is_ok() {
            anyhow::bail!(
                "storage '{}' failed .wing-volume-id check (Fail Closed)",
                st.id
            );
        }
    }

    if !args.dry_run && !args.yes && !candidates.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = candidates.iter().map(|c| c.byte_size).sum();
        if !ux::confirm_yes_no(&format!(
            "バックアップ [{}] から [{}] へ {} 件（{}）をハッシュ検証コピーで復元しますか？（バックアップ側は非破壊）",
            backup_st.id,
            dst_st.id,
            candidates.len(),
            human_bytes(total_bytes)
        ))? {
            println!("復元をキャンセルしました。");
            return Ok(());
        }
    }

    let op_group_id = format!("backup-restore-{}", chrono::Utc::now().timestamp_millis());
    let mut report = BackupRestoreReport {
        dry_run: args.dry_run,
        backup_storage_id: backup_st.id.clone(),
        dst_storage_id: dst_st.id.clone(),
        path_prefix: path_prefix.clone(),
        candidates: candidates.len(),
        restored: 0,
        would_restore: 0,
        skipped_identical: 0,
        conflicts: 0,
        errors: 0,
        bytes_restored: 0,
        items: Vec::with_capacity(candidates.len()),
    };

    for cand in candidates {
        let src_abs = match safe_join_rel_path(&backup_st.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let dst_abs = match safe_join_rel_path(&dst_st.root, &cand.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };

        let journal_id = if !args.dry_run {
            Some(db.insert_journal_entry(&JournalEntryInput {
                op_group_id: op_group_id.clone(),
                op_type: "backup_restore".to_string(),
                state: "planned".to_string(),
                host_id: Some(cfg.host.id.clone()),
                asset_id: cand.asset_id,
                file_id: Some(cand.file_id),
                src_storage_id: Some(backup_st.id.clone()),
                src_rel_path: Some(cand.rel_path.clone()),
                dst_storage_id: Some(dst_st.id.clone()),
                dst_rel_path: Some(cand.rel_path.clone()),
                expected_algo: Some(cand.hash_algo.as_str().to_string()),
                expected_hash: Some(cand.hash_hex.clone()),
                actual_hash: None,
                byte_size: Some(cand.byte_size as i64),
                error_message: None,
            })?)
        } else {
            None
        };

        let copy_res = verified_copy_file(
            &src_abs,
            &dst_abs,
            cand.hash_algo,
            Some(&cand.hash_hex),
            args.dry_run,
        );

        match copy_res.status {
            CopyStatus::WouldCopy => {
                report.would_restore += 1;
                report.bytes_restored += cand.byte_size;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "would_restore".into(),
                    detail: None,
                });
            }
            CopyStatus::Copied | CopyStatus::SkippedIdentical => {
                let is_copied = copy_res.status == CopyStatus::Copied;
                let restored_fid = if !args.dry_run {
                    Some(db.register_restored_backup_file(
                        &dst_st.id,
                        &cand,
                        cand.mtime_ns,
                        journal_id,
                    )?)
                } else {
                    None
                };
                if is_copied {
                    report.restored += 1;
                    report.bytes_restored += cand.byte_size;
                } else {
                    report.skipped_identical += 1;
                }
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: restored_fid,
                    byte_size: cand.byte_size,
                    status: if is_copied {
                        "restored".into()
                    } else {
                        "skipped_identical".into()
                    },
                    detail: copy_res.detail,
                });
            }
            CopyStatus::ConflictDifferentContent => {
                if let Some(jid) = journal_id {
                    let _ = db.update_journal_state(
                        jid,
                        "failed",
                        copy_res.hash_hex.as_deref(),
                        copy_res.detail.as_deref(),
                    );
                }
                report.conflicts += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "conflict".into(),
                    detail: copy_res.detail,
                });
            }
            CopyStatus::MissingSource | CopyStatus::Failed => {
                if let Some(jid) = journal_id {
                    let _ = db.update_journal_state(
                        jid,
                        "failed",
                        None,
                        copy_res.detail.as_deref(),
                    );
                }
                report.errors += 1;
                report.items.push(BackupRestoreItemResult {
                    rel_path: cand.rel_path,
                    asset_id: cand.asset_id,
                    restored_file_id: None,
                    byte_size: cand.byte_size,
                    status: "error".into(),
                    detail: copy_res.detail,
                });
            }
        }
    }

    if !args.dry_run && (report.restored > 0 || report.skipped_identical > 0) {
        refresh_summaries_with_spinner(&db, quiet);
    }

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Backup Restore [{}] -> [{}]: candidates={} restored={} would_restore={} skipped_identical={} conflicts={} errors={} bytes={}",
                report.backup_storage_id,
                report.dst_storage_id,
                report.candidates,
                report.restored,
                report.would_restore,
                report.skipped_identical,
                report.conflicts,
                report.errors,
                human_bytes(report.bytes_restored)
            );
            for item in report.items.iter().take(50) {
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                let asset_disp = item
                    .asset_id
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "  - [{:<17}] {} ({}, asset={}){}",
                    item.status,
                    item.rel_path,
                    human_bytes(item.byte_size),
                    asset_disp,
                    detail
                );
            }
            if report.items.len() > 50 {
                println!("  ... and {} more", report.items.len() - 50);
            }
        }
    }

    Ok(())
}


