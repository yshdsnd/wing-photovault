use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::model::StorageTier;
use wing_photovault_core::platform::TRASH_DIR_NAME;
use wing_photovault_db::{JournalEntryInput, JournalOpType, JournalState, TrashRecordInput};

use super::box_transfer::move_file_to_hidden_box;
use super::record_selector::compute_trash_expires_at;
use super::report::{print_trash_action_report, TrashActionItemResult, TrashActionReport};
use crate::cli::{OutputFormat, TrashArgs};
use crate::common::{
    catalog, fmt_vault_path, human_bytes, parse_hash_algo_str, refresh_summaries_with_spinner,
    resolve_storage_and_path_target,
};
use crate::storage_guard::{ensure_storage_online, verify_storage_volume};
use crate::ux;

pub(super) fn cmd_trash_put(
    config_path: &Path,
    args: &TrashArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let (resolved_storage, resolved_path) = resolve_storage_and_path_target(
        config_path,
        args.target.as_deref(),
        None,
        None,
    )?;

    if args.file_ids.is_empty() && args.asset_ids.is_empty() && resolved_path.is_none() {
        anyhow::bail!(
            "specify at least one target for `trash --put`: `<storage:rel_path>`, `--file-id <ID>`, or `--asset-id <ID>`"
        );
    }
    let storage_and_path = match (resolved_storage.as_deref(), resolved_path.as_deref()) {
        (Some(st), Some(p)) => Some((st, p)),
        (None, Some(_)) => anyhow::bail!("--path requires --storage <STORAGE_ID>"),
        _ => None,
    };

    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = catalog::preview_or_register_host(&cfg, args.dry_run)?;

    let candidates = db.resolve_delete_candidates(
        &args.file_ids,
        &args.asset_ids,
        storage_and_path,
        if storage_and_path.is_some() {
            None
        } else {
            resolved_storage.as_deref()
        },
    )?;

    if candidates.is_empty() {
        anyhow::bail!("no matching catalog files found to move to trash");
    }

    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let explicit_file_ids: HashSet<i64> = args.file_ids.iter().copied().collect();

    struct ActionablePut<'a> {
        cand: wing_photovault_db::DeleteCandidateRow,
        storage: &'a StorageConfig,
        abs_path: PathBuf,
        is_last_copy: bool,
    }

    let mut actionable: Vec<ActionablePut<'_>> = Vec::new();
    let mut skipped_items: Vec<TrashActionItemResult> = Vec::new();
    let mut verified_storages: HashSet<String> = HashSet::new();

    for cand in candidates {
        let is_explicit =
            explicit_file_ids.contains(&cand.file_id) || storage_and_path.is_some();

        let Some(&st) = storage_map.get(cand.storage_id.as_str()) else {
            anyhow::bail!(
                "storage '{}' for file #{} is not configured in {} (Fail Closed)",
                cand.storage_id,
                cand.file_id,
                config_path.display()
            );
        };

        // Non-negotiable invariant: NEVER touch read_only, external backup, or backup tier storages.
        if !st.allows_mutation() || st.tier == StorageTier::Backup {
            if is_explicit {
                anyhow::bail!(
                    "refusing to trash file #{} ({}): storage '{}' is protected (tier={}, access_mode={}, backup_mode={})",
                    cand.file_id,
                    fmt_vault_path(&cand.storage_id, &cand.rel_path),
                    st.id,
                    st.tier,
                    st.access_mode,
                    st.backup_mode
                );
            }
            skipped_items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: None,
                file_id: Some(cand.file_id),
                asset_id: cand.asset_id,
                storage_id: cand.storage_id,
                rel_path: cand.rel_path,
                byte_size: cand.byte_size.max(0) as u64,
                is_last_copy: false,
                status: "skipped_protected".into(),
                detail: Some(format!(
                    "protected storage (tier={}, access_mode={}, backup_mode={})",
                    st.tier, st.access_mode, st.backup_mode
                )),
            });
            continue;
        }

        if cand.presence != "present" {
            skipped_items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: None,
                file_id: Some(cand.file_id),
                asset_id: cand.asset_id,
                storage_id: cand.storage_id,
                rel_path: cand.rel_path,
                byte_size: cand.byte_size.max(0) as u64,
                is_last_copy: false,
                status: "skipped_not_present".into(),
                detail: Some(format!(
                    "presence='{}' (use `wingpv missing --prune` for DB-only cleanup)",
                    cand.presence
                )),
            });
            continue;
        }

        ensure_storage_online(st, "source")?;

        if verified_storages.insert(st.id.clone()) {
            verify_storage_volume(&db, st, "source")?;
        }

        let abs_path = safe_join_rel_path(&st.root, &cand.rel_path, false)
            .map_err(|e| anyhow::anyhow!("unsafe path for file #{}: {e}", cand.file_id))?;

        match std::fs::symlink_metadata(&abs_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    anyhow::bail!(
                        "refusing to trash symlink at {} (Fail Closed)",
                        abs_path.display()
                    );
                }
                if !meta.is_file() {
                    anyhow::bail!(
                        "refusing to trash non-regular file at {} (Fail Closed)",
                        abs_path.display()
                    );
                }
            }
            Err(err) => {
                anyhow::bail!(
                    "target file does not exist on disk ({}): {err}",
                    abs_path.display()
                );
            }
        }

        actionable.push(ActionablePut {
            cand,
            storage: st,
            abs_path,
            is_last_copy: false,
        });
    }

    let mut targeted_per_content: HashMap<i64, i64> = HashMap::new();
    for item in &actionable {
        if let Some(cid) = item.cand.content_id {
            *targeted_per_content.entry(cid).or_insert(0) += 1;
        }
    }
    let mut last_copy_count = 0usize;
    for item in &mut actionable {
        let targeted = item
            .cand
            .content_id
            .and_then(|cid| targeted_per_content.get(&cid).copied())
            .unwrap_or(1);
        let remaining = item.cand.total_present_copies_of_content - targeted;
        if remaining <= 0 {
            item.is_last_copy = true;
            last_copy_count += 1;
        }
    }

    let total_bytes: u64 = actionable
        .iter()
        .map(|a| a.cand.byte_size.max(0) as u64)
        .sum();
    let mut report = TrashActionReport {
        action: "put".into(),
        dry_run: args.dry_run,
        matched: actionable.len() + skipped_items.len(),
        succeeded: 0,
        would_apply: 0,
        last_copy_count,
        skipped: skipped_items.len(),
        errors: 0,
        total_bytes: 0,
        deleted_orphan_assets: 0,
        deleted_orphan_contents: 0,
        items: skipped_items,
    };

    if args.dry_run {
        for item in &actionable {
            let sz = item.cand.byte_size.max(0) as u64;
            let blocked_last_copy = item.is_last_copy && !args.allow_last_copy;
            if blocked_last_copy {
                report.skipped += 1;
            } else {
                report.count_applied_or_planned(sz);
            }
            report.items.push(TrashActionItemResult {
                trash_record_id: None,
                quarantine_record_id: None,
                file_id: Some(item.cand.file_id),
                asset_id: item.cand.asset_id,
                storage_id: item.cand.storage_id.clone(),
                rel_path: item.cand.rel_path.clone(),
                byte_size: sz,
                is_last_copy: item.is_last_copy,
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
                } else if item.is_last_copy {
                    Some(format!(
                        "LAST REMAINING COPY (--allow-last-copy set) — O(1) rename -> {}/{TRASH_DIR_NAME}/...",
                        item.storage.root.display()
                    ))
                } else {
                    Some(format!(
                        "O(1) rename -> {}/{TRASH_DIR_NAME}/...",
                        item.storage.root.display()
                    ))
                },
            });
        }
        return print_trash_action_report(&report, format);
    }

    if actionable.is_empty() {
        return print_trash_action_report(&report, format);
    }

    if last_copy_count > 0 && !args.allow_last_copy {
        anyhow::bail!(
            "refusing to move {last_copy_count} LAST-COPY file(s) into trash without `--allow-last-copy` (preview with `-n` first)"
        );
    }

    if !args.yes {
        let prompt = if last_copy_count > 0 {
            format!(
                "警告: カタログ内で最後の 1 コピーとなる {last_copy_count} 件を含む計 {} 件（{}）をゴミ箱（.wing-photovault-trash）へ移動しますか？",
                actionable.len(),
                human_bytes(total_bytes)
            )
        } else {
            format!(
                "管理対象ファイル {} 件（{}）をゴミ箱（.wing-photovault-trash）へ移動しますか？",
                actionable.len(),
                human_bytes(total_bytes)
            )
        };
        if !ux::confirm_yes_no(&prompt)? {
            println!("ゴミ箱への移動をキャンセルしました。");
            return Ok(());
        }
    }

    let op_stamp = Utc::now().format("%Y%m%dT%H%M%S_%3f").to_string();
    let op_group_id = format!("trash-put-{}", Utc::now().timestamp_millis());
    let expires_at = compute_trash_expires_at(cfg.trash.retention_days);

    for item in actionable {
        let content_id = match item.cand.content_id {
            Some(cid) => cid,
            None => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: item.cand.byte_size.max(0) as u64,
                    is_last_copy: item.is_last_copy,
                    status: "error".into(),
                    detail: Some("missing content_id in catalog (run `wingpv scan` first)".into()),
                });
                continue;
            }
        };
        let hash_algo_str = item
            .cand
            .hash_algo
            .clone()
            .unwrap_or_else(|| "blake3".to_string());
        let hash_hex = item.cand.hash_hex.clone().unwrap_or_default();
        let algo = parse_hash_algo_str(&hash_algo_str);

        let trash_box_root = item.storage.root.join(TRASH_DIR_NAME);
        let trash_rel = format!("{op_stamp}/{}", item.cand.rel_path);
        let trash_abs = match safe_join_rel_path(&trash_box_root, &trash_rel, false) {
            Ok(p) => p,
            Err(err) => {
                report.errors += 1;
                report.items.push(TrashActionItemResult {
                    trash_record_id: None,
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: item.cand.byte_size.max(0) as u64,
                    is_last_copy: item.is_last_copy,
                    status: "error".into(),
                    detail: Some(err),
                });
                continue;
            }
        };
        let trash_abs_str = trash_abs.to_string_lossy().into_owned();

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::TrashPut,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: item.cand.asset_id,
            file_id: Some(item.cand.file_id),
            src_storage_id: Some(item.storage.id.clone()),
            src_rel_path: Some(item.cand.rel_path.clone()),
            dst_storage_id: Some(item.storage.id.clone()),
            dst_rel_path: Some(trash_abs_str.clone()),
            expected_algo: Some(hash_algo_str.clone()),
            expected_hash: (!hash_hex.is_empty()).then_some(hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(item.cand.byte_size),
            error_message: item
                .is_last_copy
                .then(|| "last_copy_confirmed".to_string()),
        })?;

        match move_file_to_hidden_box(&item.abs_path, &trash_abs, algo, &hash_hex, false) {
            Ok(_) => {
                let tid = db.commit_trash_record(
                    &TrashRecordInput {
                        file_id: item.cand.file_id,
                        asset_id: item.cand.asset_id,
                        content_id,
                        orig_storage_id: item.cand.storage_id.clone(),
                        orig_rel_path: item.cand.rel_path.clone(),
                        orig_role: item.cand.role.clone(),
                        trash_path: trash_abs_str,
                        hash_algo: hash_algo_str,
                        hash_hex,
                        byte_size: item.cand.byte_size,
                        reason: "user_put".to_string(),
                        is_last_copy: item.is_last_copy,
                        expires_at: expires_at.clone(),
                    },
                    Some(jid),
                )?;
                let sz = item.cand.byte_size.max(0) as u64;
                report.count_applied_or_planned(sz);
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(tid),
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: sz,
                    is_last_copy: item.is_last_copy,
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
                    quarantine_record_id: None,
                    file_id: Some(item.cand.file_id),
                    asset_id: item.cand.asset_id,
                    storage_id: item.cand.storage_id,
                    rel_path: item.cand.rel_path,
                    byte_size: item.cand.byte_size.max(0) as u64,
                    is_last_copy: item.is_last_copy,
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

