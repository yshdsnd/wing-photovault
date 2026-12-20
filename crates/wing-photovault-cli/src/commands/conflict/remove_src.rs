use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::model::StorageTier;
use wing_photovault_core::platform::{QUARANTINE_DIR_NAME, TRASH_DIR_NAME};
use wing_photovault_db::{
    JournalEntryInput, JournalOpType, JournalState, QuarantineRecordInput, TrashRecordInput,
};

use super::diagnose::diagnose_conflict_pair;
use super::report::{print_remove_src, ConflictRemoveSrcItem, ConflictRemoveSrcReport};
use super::selection::conflict_pairs;
use crate::cli::{ConflictArgs, OutputFormat, ResolveConflictMode};
use crate::common::{
    catalog, human_bytes, parse_hash_algo_str, refresh_summaries_with_spinner, start_spinner,
};
use crate::trash::box_transfer::move_file_to_hidden_box;
use crate::trash::record_selector::compute_trash_expires_at;
use crate::ux;

/// Handle `wingpv conflict [TARGET] --resolve quarantine` and `--resolve trash`:
/// moves the conflicting `src` file into quarantine or `.wing-photovault-trash/` without touching `bak`.
pub(super) fn cmd_conflict_remove_src(
    config_path: &Path,
    storage_filter: Option<&str>,
    path_filter: Option<&str>,
    args: &ConflictArgs,
    mode: ResolveConflictMode,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = catalog::preview_or_register_host(&cfg, args.dry_run)?;

    let sp = start_spinner(
        quiet || !matches!(format, OutputFormat::Text),
        "同パス内容衝突をカタログから検索中...",
    );
    let raw_pairs = conflict_pairs(
        &db,
        &cfg,
        storage_filter,
        path_filter,
        args.backup.as_deref(),
    )?;
    sp.finish_and_clear();

    // Deduplicate by src.file_id (in case multiple backup storages conflict with the same src file)
    let mut seen_src: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut pairs = Vec::new();
    for (s, d) in raw_pairs {
        if seen_src.insert(s.file_id) {
            if args.only_corrupt {
                let diag = diagnose_conflict_pair(&cfg, &s, &d);
                if !diag.source_is_corrupt() {
                    continue;
                }
            }
            pairs.push((s, d));
        }
    }

    let storage_map: std::collections::HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut prepared = Vec::with_capacity(pairs.len());
    let mut last_copy_count = 0usize;
    let mut total_bytes = 0u64;
    for (s, d) in pairs {
        let is_last_copy = match s.content_id {
            Some(cid) => db.count_present_copies_for_content(cid, Some(s.file_id))? == 0,
            None => true,
        };
        if is_last_copy {
            last_copy_count += 1;
        }
        total_bytes = total_bytes.saturating_add(s.byte_size.max(0) as u64);
        prepared.push((s, d, is_last_copy));
    }

    let mode_label = match mode {
        ResolveConflictMode::Quarantine => "quarantine",
        ResolveConflictMode::Trash => "trash",
        _ => unreachable!(),
    };

    if !args.dry_run {
        if mode == ResolveConflictMode::Trash && last_copy_count > 0 && !args.allow_last_copy {
            anyhow::bail!(
                "refusing to trash {last_copy_count} conflicting source file(s) with no other copy of their content hash; preview with `-n` or pass `--allow-last-copy`"
            );
        }
        if !args.yes && !prepared.is_empty() && matches!(format, OutputFormat::Text) {
            let dest_desc = if mode == ResolveConflictMode::Trash {
                "ゴミ箱（.wing-photovault-trash）"
            } else {
                "隔離ボックス（quarantine）"
            };
            let warn = if last_copy_count > 0 {
                format!("（うち LAST COPY {last_copy_count} 件を含む）")
            } else {
                String::new()
            };
            if !ux::confirm_yes_no(&format!(
                "衝突している管理対象ファイル {} 件（{}）{}を{dest_desc}へ移動しますか？（バックアップ側は非破壊）",
                prepared.len(),
                human_bytes(total_bytes),
                warn
            ))? {
                println!("処理をキャンセルしました。");
                return Ok(());
            }
        }
    }

    let explicit_q_root: Option<PathBuf> = if let Some(dir) = args.quarantine_dir.as_ref() {
        Some(dir.clone())
    } else {
        cfg.storages
            .iter()
            .find(|s| s.tier == StorageTier::Quarantine && s.allows_mutation())
            .map(|qs| qs.root.clone())
    };
    let op_stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!(
        "conflict-{mode_label}-{}",
        chrono::Utc::now().timestamp_millis()
    );
    let expires_at = compute_trash_expires_at(cfg.trash.retention_days);

    let mut report = ConflictRemoveSrcReport {
        mode: mode_label.to_string(),
        dry_run: args.dry_run,
        matched: prepared.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: 0,
        errors: 0,
        total_bytes: 0,
        items: Vec::with_capacity(prepared.len()),
    };

    for (src, dst, is_last_copy) in prepared {
        let sz = src.byte_size.max(0) as u64;
        let Some(&st) = storage_map.get(src.storage_id.as_str()) else {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some("source storage not configured".into()),
            });
            continue;
        };
        if !st.allows_mutation() || st.tier == StorageTier::Backup || !st.root.is_dir() {
            report.skipped += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "skipped_unsafe".into(),
                record_id: None,
                detail: Some("source storage is protected or offline (Fail Closed)".into()),
            });
            continue;
        }
        let src_abs = match safe_join_rel_path(&st.root, &src.rel_path, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(err),
                });
                continue;
            }
        };
        if !src_abs.is_file() {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some(format!(
                    "source file missing on disk: {}",
                    src_abs.display()
                )),
            });
            continue;
        }
        let Some(content_id) = src.content_id else {
            report.errors += 1;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: "error".into(),
                record_id: None,
                detail: Some("missing content_id in catalog".into()),
            });
            continue;
        };
        let hash_algo_str = src
            .hash_algo
            .clone()
            .unwrap_or_else(|| "blake3".to_string());
        let hash_hex = src.hash_hex.clone().unwrap_or_default();
        let algo = parse_hash_algo_str(&hash_algo_str);

        let (box_root, box_rel) = match mode {
            ResolveConflictMode::Quarantine => match explicit_q_root.as_ref() {
                Some(qr) => (
                    qr.clone(),
                    format!("{op_stamp}/{}/{}", src.storage_id, src.rel_path),
                ),
                None => (
                    st.root.join(QUARANTINE_DIR_NAME),
                    format!("{op_stamp}/{}", src.rel_path),
                ),
            },
            ResolveConflictMode::Trash => (
                st.root.join(TRASH_DIR_NAME),
                format!("{op_stamp}/{}", src.rel_path),
            ),
            _ => unreachable!(),
        };
        let box_abs = match safe_join_rel_path(&box_root, &box_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(err),
                });
                continue;
            }
        };
        let box_abs_str = box_abs.to_string_lossy().into_owned();

        if args.dry_run {
            report.would_apply += 1;
            report.total_bytes += sz;
            report.items.push(ConflictRemoveSrcItem {
                src_storage_id: src.storage_id,
                dst_storage_id: dst.storage_id,
                rel_path: src.rel_path,
                byte_size: sz,
                is_last_copy,
                status: format!("would_{mode_label}"),
                record_id: None,
                detail: Some(box_abs_str),
            });
            continue;
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: match mode {
                ResolveConflictMode::Quarantine => JournalOpType::ConflictQuarantine,
                ResolveConflictMode::Trash => JournalOpType::ConflictTrash,
                _ => unreachable!(),
            },
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: src.asset_id,
            file_id: Some(src.file_id),
            src_storage_id: Some(src.storage_id.clone()),
            src_rel_path: Some(src.rel_path.clone()),
            dst_storage_id: Some(src.storage_id.clone()),
            dst_rel_path: Some(box_abs_str.clone()),
            expected_algo: Some(hash_algo_str.clone()),
            expected_hash: (!hash_hex.is_empty()).then_some(hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(src.byte_size),
            error_message: is_last_copy.then(|| "last_copy_confirmed".to_string()),
        })?;

        match move_file_to_hidden_box(&src_abs, &box_abs, algo, &hash_hex, false) {
            Ok(_) => {
                let rec_id = match mode {
                    ResolveConflictMode::Quarantine => {
                        let qid = db.commit_quarantine_record(&QuarantineRecordInput {
                            file_id: src.file_id,
                            asset_id: src.asset_id,
                            content_id,
                            orig_storage_id: src.storage_id.clone(),
                            orig_rel_path: src.rel_path.clone(),
                            orig_role: src.role.clone(),
                            quarantine_path: box_abs_str,
                            hash_algo: hash_algo_str,
                            hash_hex,
                            byte_size: src.byte_size,
                            reason: format!("conflict:{}", dst.storage_id),
                        })?;
                        db.update_journal_state(jid, JournalState::Committed, None, None)?;
                        qid
                    }
                    ResolveConflictMode::Trash => db.commit_trash_record(
                        &TrashRecordInput {
                            file_id: src.file_id,
                            asset_id: src.asset_id,
                            content_id,
                            orig_storage_id: src.storage_id.clone(),
                            orig_rel_path: src.rel_path.clone(),
                            orig_role: src.role.clone(),
                            trash_path: box_abs_str,
                            hash_algo: hash_algo_str,
                            hash_hex,
                            byte_size: src.byte_size,
                            reason: format!("conflict:{}", dst.storage_id),
                            is_last_copy,
                            expires_at: expires_at.clone(),
                        },
                        Some(jid),
                    )?,
                    _ => unreachable!(),
                };
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: format!("{mode_label}d"),
                    record_id: Some(rec_id),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("{err}");
                let _ = db.update_journal_state(jid, JournalState::Failed, None, Some(&msg));
                report.errors += 1;
                report.items.push(ConflictRemoveSrcItem {
                    src_storage_id: src.storage_id,
                    dst_storage_id: dst.storage_id,
                    rel_path: src.rel_path,
                    byte_size: sz,
                    is_last_copy,
                    status: "error".into(),
                    record_id: None,
                    detail: Some(msg),
                });
            }
        }
    }

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }
    print_remove_src(&report, format)
}
