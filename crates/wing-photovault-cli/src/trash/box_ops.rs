use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::model::{current_host_os, StorageTier};
use wing_photovault_core::platform::{QUARANTINE_DIR_NAME, TRASH_DIR_NAME};
use wing_photovault_db::{
    Database, JournalEntryInput, JournalOpType, JournalState, TrashRecordInput,
};

use super::box_transfer::move_file_to_hidden_box;
use super::record_selector::{compute_trash_expires_at, parse_id_spec};
use super::report::{print_trash_action_report, TrashActionItemResult, TrashActionReport};
use crate::cli::OutputFormat;
use crate::common::{human_bytes, parse_hash_algo_str, refresh_summaries_with_spinner};
use crate::storage_guard::{guard_storage, StoragePolicy};
use crate::ux;

/// Verify that a storage is writable, online, and passes `.wing-volume-id` identity checks.
fn verify_storage_writable_and_identity(
    db: &Database,
    st: &StorageConfig,
    role_label: &str,
) -> Result<()> {
    guard_storage(db, st, StoragePolicy::MutableStorage, role_label)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_quarantine_to_trash(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    allow_last_copy: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if spec.is_none() && !all {
        anyhow::bail!(
            "specify quarantine record ID(s) (`--trash <SPEC>`, e.g. `1-5,10`) or `--trash-all`"
        );
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if dry_run {
        Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id)
    } else {
        let db = Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id);
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let targets = if all {
        db.list_quarantine_records(true, None)?
    } else {
        let ids = parse_id_spec(spec.unwrap())?;
        let mut selected = Vec::with_capacity(ids.len());
        for qid in ids {
            match db.get_quarantine_record(qid)? {
                Some(r) if r.status == "quarantined" => selected.push(r),
                Some(r) => anyhow::bail!("quarantine record #{qid} is already '{}'", r.status),
                None => anyhow::bail!("quarantine record #{qid} not found"),
            }
        }
        selected
    };

    let mut target_items = Vec::with_capacity(targets.len());
    let mut last_copy_count = 0usize;
    for rec in targets {
        let present_copies = db.count_present_copies_for_content(rec.content_id, None)?;
        // A file quarantined by `conflict --resolve use-backup` has its own (corrupt/shrunk)
        // content_id with 0 other copies, but is NOT a last-copy photo if the healthy replacement
        // is confirmed present at the original path.
        let replaced_at_orig_path = rec.reason.starts_with("resolve-conflict: replaced from ")
            && db
                .get_file_conflict_detail(&rec.orig_storage_id, &rec.orig_rel_path)?
                .map(|d| d.presence == "present")
                .unwrap_or(false);
        let is_last_copy = present_copies == 0 && !replaced_at_orig_path;
        if is_last_copy {
            last_copy_count += 1;
        }
        target_items.push((rec, is_last_copy));
    }

    let total_bytes: u64 = target_items
        .iter()
        .map(|(r, _)| r.byte_size.max(0) as u64)
        .sum();

    if !dry_run {
        if last_copy_count > 0 && !allow_last_copy {
            anyhow::bail!(
                "refusing to move {last_copy_count} LAST-COPY quarantined file(s) to trash without `--allow-last-copy` (preview with `-n` first)"
            );
        }
        if !yes && !target_items.is_empty() && matches!(format, OutputFormat::Text) {
            let prompt = if last_copy_count > 0 {
                format!(
                    "警告: 他に健全コピーがない {last_copy_count} 件を含む隔離ファイル {} 件（{}）をゴミ箱へ移動しますか？",
                    target_items.len(),
                    human_bytes(total_bytes)
                )
            } else {
                format!(
                    "隔離中のファイル {} 件（{}）をゴミ箱（.wing-photovault-trash）へ移動しますか？",
                    target_items.len(),
                    human_bytes(total_bytes)
                )
            };
            if !ux::confirm_yes_no(&prompt)? {
                println!("ゴミ箱への移動をキャンセルしました。");
                return Ok(());
            }
        }
    }

    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let op_stamp = Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("quarantine-to-trash-{}", Utc::now().timestamp_millis());
    let expires_at = compute_trash_expires_at(cfg.trash.retention_days);

    let mut report = TrashActionReport {
        action: "quarantine-to-trash".into(),
        dry_run,
        matched: target_items.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: Vec::new(),
    };

    for (rec, is_last_copy) in target_items {
        let sz = rec.byte_size.max(0) as u64;
        let Some(&st) = storage_map.get(rec.orig_storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                detail: Some("original storage not configured".into()),
            });
            continue;
        };
        if let Err(err) = verify_storage_writable_and_identity(&db, st, "original") {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                detail: Some(err.to_string()),
            });
            continue;
        }
        let q_path = PathBuf::from(&rec.quarantine_path);
        if !q_path.is_file() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                detail: Some(format!("quarantined file missing on disk: {}", q_path.display())),
            });
            continue;
        }
        let trash_box_root = st.root.join(TRASH_DIR_NAME);
        let trash_rel = format!("{op_stamp}/{}", rec.orig_rel_path);
        let trash_abs = match safe_join_rel_path(&trash_box_root, &trash_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: Some(rec.id),
                    file_id: Some(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let trash_abs_str = trash_abs.to_string_lossy().into_owned();
        let algo = parse_hash_algo_str(&rec.hash_algo);

        if dry_run {
            let blocked_last_copy = is_last_copy && !allow_last_copy;
            if blocked_last_copy {
                report.skipped += 1;
            } else {
                report.would_apply += 1;
                report.total_bytes += sz;
            }
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: Some(rec.id),
                file_id: Some(rec.file_id),
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy,
                status: if blocked_last_copy {
                    "blocked_last_copy".into()
                } else {
                    "would_trash".into()
                },
                detail: if blocked_last_copy {
                    Some(
                        "LAST REMAINING COPY in catalog — would be REFUSED without --allow-last-copy"
                            .into(),
                    )
                } else {
                    Some(trash_abs_str)
                },
            });
            continue;
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::QuarantineToTrash,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: Some(rec.file_id),
            src_storage_id: None,
            src_rel_path: Some(rec.quarantine_path.clone()),
            dst_storage_id: Some(rec.orig_storage_id.clone()),
            dst_rel_path: Some(trash_abs_str.clone()),
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: is_last_copy.then(|| "last_copy_confirmed".to_string()),
        })?;

        match move_file_to_hidden_box(&q_path, &trash_abs, algo, &rec.hash_hex, false) {
            Ok(_) => {
                let tid = db.commit_quarantine_to_trash(
                    rec.id,
                    &TrashRecordInput {
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        content_id: rec.content_id,
                        orig_storage_id: rec.orig_storage_id.clone(),
                        orig_rel_path: rec.orig_rel_path.clone(),
                        orig_role: rec.orig_role.clone(),
                        trash_path: trash_abs_str,
                        hash_algo: rec.hash_algo.clone(),
                        hash_hex: rec.hash_hex.clone(),
                        byte_size: rec.byte_size,
                        reason: format!("quarantine:{}", rec.reason),
                        is_last_copy,
                        expires_at: expires_at.clone(),
                    },
                    Some(jid),
                )?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(tid),
                    quarantine_record_id: Some(rec.id),
                    file_id: Some(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "trashed".into(),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, JournalState::Failed, None, Some(&msg));
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: Some(rec.id),
                    file_id: Some(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn cmd_trash_to_quarantine(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    if spec.is_none() && !all {
        anyhow::bail!(
            "specify trash record ID(s) (`--quarantine <SPEC>`, e.g. `1-5,10`) or `--quarantine-all`"
        );
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = if dry_run {
        Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id)
    } else {
        let db = Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id);
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

    let now = Utc::now().to_rfc3339();
    let targets = if all {
        db.list_trash_records(true, false, &now, None)?
    } else {
        let ids = parse_id_spec(spec.unwrap())?;
        let mut selected = Vec::with_capacity(ids.len());
        for tid in ids {
            match db.get_trash_record(tid)? {
                Some(r) if r.status == "trashed" => selected.push(r),
                Some(r) => anyhow::bail!("trash record #{tid} is already '{}'", r.status),
                None => anyhow::bail!("trash record #{tid} not found"),
            }
        }
        selected
    };

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();
        if !ux::confirm_yes_no(&format!(
            "ゴミ箱のファイル {} 件（{}）を隔離（quarantine）へ戻しますか？",
            targets.len(),
            human_bytes(total_bytes)
        ))? {
            println!("隔離への移動をキャンセルしました。");
            return Ok(());
        }
    }

    let explicit_q_storage: Option<&StorageConfig> = cfg
        .storages
        .iter()
        .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation());
    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let op_stamp = Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("trash-to-quarantine-{}", Utc::now().timestamp_millis());

    let mut report = TrashActionReport {
        action: "trash-to-quarantine".into(),
        dry_run,
        matched: targets.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count: targets.iter().filter(|r| r.is_last_copy).count(),
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: Vec::new(),
    };

    let explicit_q_check: Option<std::result::Result<(), String>> = explicit_q_storage.map(|q_st| {
        verify_storage_writable_and_identity(&db, q_st, "quarantine destination")
            .map_err(|e| e.to_string())
    });

    let mut reserved_paths: HashSet<PathBuf> = HashSet::new();

    for rec in targets {
        let sz = rec.byte_size.max(0) as u64;
        if rec.file_id.is_none() || rec.content_id.is_none() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some("trash record missing file_id or content_id (Fail Closed)".into()),
            });
            continue;
        }
        let Some(&st) = storage_map.get(rec.orig_storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some("original storage not configured".into()),
            });
            continue;
        };
        if let Err(err) = verify_storage_writable_and_identity(&db, st, "original") {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some(err.to_string()),
            });
            continue;
        }
        if let Some(Err(q_err)) = explicit_q_check.as_ref() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some(q_err.clone()),
            });
            continue;
        }
        let src_trash = PathBuf::from(&rec.trash_path);
        if !src_trash.is_file() {
            report.errors += 1;
            report.items.push(TrashActionItemResult {
                trash_record_id: Some(rec.id),
                quarantine_record_id: None,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                storage_id: rec.orig_storage_id,
                rel_path: rec.orig_rel_path,
                byte_size: sz,
                is_last_copy: rec.is_last_copy,
                status: "error".into(),
                detail: Some(format!("trashed file missing on disk: {}", src_trash.display())),
            });
            continue;
        }

        let (q_root, base_q_rel) = match explicit_q_storage {
            Some(q_st) => (q_st.root.clone(), format!("{}/{}", rec.orig_storage_id, rec.orig_rel_path)),
            None => (st.root.join(QUARANTINE_DIR_NAME), rec.orig_rel_path.clone()),
        };
        let mut q_abs = match safe_join_rel_path(&q_root, &base_q_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        if q_abs.exists() || reserved_paths.contains(&q_abs) {
            let stamped_rel = format!("{op_stamp}/{base_q_rel}");
            match safe_join_rel_path(&q_root, &stamped_rel, false) {
                Ok(p) => q_abs = p,
                Err(err) => {
                    report.errors += 1;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "error".into(),
                        detail: Some(err),
                    });
                    continue;
                }
            }
        }
        reserved_paths.insert(q_abs.clone());
        let q_abs_str = q_abs.to_string_lossy().into_owned();
        let algo = parse_hash_algo_str(&rec.hash_algo);

        if dry_run {
            match move_file_to_hidden_box(&src_trash, &q_abs, algo, &rec.hash_hex, true) {
                Ok(_) => {
                    report.would_apply += 1;
                    report.total_bytes += sz;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "would_quarantine".into(),
                        detail: Some(q_abs_str),
                    });
                }
                Err(err) => {
                    report.errors += 1;
                    report.items.push(TrashActionItemResult {
                        trash_record_id: Some(rec.id),
                        quarantine_record_id: None,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        storage_id: rec.orig_storage_id,
                        rel_path: rec.orig_rel_path,
                        byte_size: sz,
                        is_last_copy: rec.is_last_copy,
                        status: "error".into(),
                        detail: Some(err.to_string()),
                    });
                }
            }
            continue;
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::TrashToQuarantine,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: rec.file_id,
            src_storage_id: Some(rec.orig_storage_id.clone()),
            src_rel_path: Some(rec.trash_path.clone()),
            dst_storage_id: None,
            dst_rel_path: Some(q_abs_str.clone()),
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: None,
        })?;

        match move_file_to_hidden_box(&src_trash, &q_abs, algo, &rec.hash_hex, false) {
            Ok(_) => {
                let qid = db.commit_trash_to_quarantine(rec.id, &q_abs_str, Some(jid))?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: Some(qid),
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "quarantined".into(),
                    detail: Some(q_abs_str),
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, JournalState::Failed, None, Some(&msg));
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}
