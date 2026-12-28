use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::{safe_join_rel_path, verified_copy_file, CopyStatus};
use wing_photovault_core::model::{BackupMode, StorageTier};
use wing_photovault_core::safety_lock::LockMode;
use wing_photovault_db::{
    ControlRequest, JobPriority, JobProgressUpdate, JournalEntryInput, JournalOpType, JournalState,
    ResumePolicy,
};

use crate::cli::{BackupArgs, OutputFormat};
use crate::commands::move_cmd::{parse_tier_keyword, select_writable_storages_for_tier};
use crate::common::job_session::{JobSession, JobSessionSpec};
use crate::common::{
    catalog, human_bytes, refresh_summaries_with_spinner, resolve_cli_date_range,
    resolve_storage_and_path_target,
};
use crate::storage_guard::{
    check_storage_policy, ensure_storage_online, verify_storage_volume, StoragePolicy,
};
use crate::ux;

use super::render::render_backup_restore_report;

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

    let (from_date, to_date) = resolve_cli_date_range(
        args.date.as_deref(),
        args.since.as_deref(),
        args.until.as_deref(),
    )?;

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
        let db_ro = catalog::preview(&cfg)?;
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
            anyhow::bail!(
                "no matching files found on any online backup storage for the given filter"
            );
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
        let db_ro = catalog::preview(&cfg)?;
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
        anyhow::bail!(
            "restore source and destination storage cannot be the same (`{}`)",
            backup_st.id
        );
    }
    check_storage_policy(dst_st, StoragePolicy::ManagedWrite, "destination")?;
    ensure_storage_online(dst_st, "destination")?;

    {
        let db_pre = catalog::preview(&cfg)?;
        verify_storage_volume(&db_pre, backup_st, "backup")?;
        verify_storage_volume(&db_pre, dst_st, "destination")?;
    }

    if !args.dry_run && !args.yes && !candidates.is_empty() && matches!(format, OutputFormat::Text)
    {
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
    let (mut job_session, mut db): (Option<JobSession>, _) =
        if !args.dry_run && (!candidates.is_empty() || crate::common::job_session::has_adopted_job())
        {
        let storage_locks = vec![
            (backup_st.id.clone(), LockMode::Shared),
            (dst_st.id.clone(), LockMode::Exclusive),
        ];
        let declared_resources =
            JobSessionSpec::declare_resources(LockMode::Shared, storage_locks.clone());
        let (session, db) = JobSession::start(
            &cfg,
            JobSessionSpec {
                op_type: "backup-restore".to_string(),
                op_group_id: Some(op_group_id.clone()),
                args_json: serde_json::json!({
                    "backup_storage_id": backup_st.id,
                    "dst_storage_id": dst_st.id,
                    "path_prefix": path_prefix,
                    "limit": limit,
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
        // Re-verify policies, online status, and volume identities AFTER acquiring locks and
        // returning from any interactive confirmation prompt (Fail Closed).
        check_storage_policy(dst_st, StoragePolicy::ManagedWrite, "destination")?;
        ensure_storage_online(backup_st, "backup")?;
        ensure_storage_online(dst_st, "destination")?;
        verify_storage_volume(&db, backup_st, "backup")?;
        verify_storage_volume(&db, dst_st, "destination")?;
        (Some(session), db)
    } else {
        (None, catalog::preview(&cfg)?)
    };

    let total_candidates = candidates.len() as u64;
    let op_group_id = job_session
        .as_ref()
        .and_then(|s| s.op_group_id())
        .map(str::to_string)
        .unwrap_or(op_group_id);
    let mut stopped_by_control: Option<ControlRequest> = None;
    if let Some(session) = job_session.as_mut() {
        let ctrl = session.poll_control_now();
        if ctrl != ControlRequest::None {
            stopped_by_control = Some(ctrl);
        }
    }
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

    if stopped_by_control.is_none() {
        for cand in candidates {
            if let Some(session) = job_session.as_mut() {
                let ctrl = session.poll_control();
                if ctrl != ControlRequest::None {
                    stopped_by_control = Some(ctrl);
                    break;
                }
            }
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
            Some(
                db.insert_journal_entry(
                    &JournalEntryInput::new(
                        op_group_id.clone(),
                        JournalOpType::BackupRestore,
                        JournalState::Planned,
                    )
                    .with_host(cfg.host.id.clone())
                    .with_asset_id(cand.asset_id)
                    .with_file_id(Some(cand.file_id))
                    .with_src(Some(backup_st.id.clone()), Some(cand.rel_path.clone()))
                    .with_dst(Some(dst_st.id.clone()), Some(cand.rel_path.clone()))
                    .with_expected_hash(cand.hash_algo.as_str(), Some(cand.hash_hex.clone()))
                    .with_byte_size(cand.byte_size),
                )?,
            )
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
                        JournalState::Failed,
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
                        JournalState::Failed,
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

        if let Some(session) = job_session.as_mut() {
            let done_count =
                (report.restored + report.skipped_identical + report.conflicts + report.errors)
                    as u64;
            session.report_progress(JobProgressUpdate {
                phase: Some(format!("restoring:{}", dst_st.id)),
                progress_done: done_count,
                progress_total: Some(total_candidates),
                progress_unit: Some("files".to_string()),
                bytes_done: report.bytes_restored,
                bytes_total: None,
                rate_bps: None,
                eta_secs: None,
                message: None,
            });
        }
        }
    }

    if !args.dry_run && (report.restored > 0 || report.skipped_identical > 0) {
        refresh_summaries_with_spinner(&db, quiet);
    }

    // Close the SQLite catalog connection before releasing Catalog(Shared).
    drop(db);

    if let Some(session) = job_session {
        if let Some(ctrl) = stopped_by_control {
            session.finish_control(ctrl, Some("backup-restore stopped by control request"));
        } else if report.conflicts > 0 || report.errors > 0 {
            session.finish_failed(
                Some("backup restore incomplete"),
                Some("BACKUP_RESTORE_INCOMPLETE"),
            );
        } else {
            session.finish_completed(None);
        }
    }

    render_backup_restore_report(&report, format)?;

    anyhow::ensure!(
        args.dry_run || stopped_by_control.is_some() || (report.conflicts == 0 && report.errors == 0),
        "backup restore incomplete"
    );
    Ok(())
}
