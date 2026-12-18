pub(crate) mod box_transfer;
pub(crate) mod record_selector;
pub(crate) mod restore_destination;
mod box_ops;
mod report;

pub(crate) use box_ops::cmd_quarantine_to_trash;

use box_ops::cmd_trash_to_quarantine;
use box_transfer::move_file_to_hidden_box;
use record_selector::{compute_trash_expires_at, parse_id_spec};
use report::{print_trash_action_report, TrashActionItemResult, TrashActionReport, TrashListReport};
use restore_destination::{
    build_vault_restore_dest, parse_restore_to_spec, resolve_single_restore_dest,
};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::model::{current_host_os, StorageTier};
use wing_photovault_core::platform::TRASH_DIR_NAME;
use crate::storage_guard::{ensure_storage_online, verify_storage_volume};
use wing_photovault_db::{
    Database, JournalEntryInput, JournalOpType, JournalState, RestoreCommitMode, TrashRecordInput,
};

use crate::cli::{OutputFormat, TrashArgs};
use crate::common::{
    fmt_vault_path, human_bytes, parse_hash_algo_str, refresh_summaries_with_spinner,
    resolve_storage_and_path_target,
};
use crate::{ui, ux};

pub(crate) fn cmd_trash(
    config_path: &Path,
    args: &TrashArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let has_mutation = args.put
        || args.restore.is_some()
        || args.restore_all
        || args.quarantine.is_some()
        || args.quarantine_all
        || args.delete.is_some()
        || args.clean;
    if args.list && has_mutation {
        anyhow::bail!(
            "cannot combine `--list` with `--put`, `--restore`, `--restore-all`, `--quarantine`, `--quarantine-all`, `--delete`, or `--clean`"
        );
    }
    if (args.to.is_some() || args.rename_on_conflict)
        && !(args.restore.is_some() || args.restore_all)
    {
        anyhow::bail!(
            "`--to` and `--rename-on-conflict` require `--restore <SPEC>` or `--restore-all`"
        );
    }
    if args.put {
        return cmd_trash_put(config_path, args, quiet, format);
    }
    if args.restore.is_some() || args.restore_all {
        return cmd_trash_restore(
            config_path,
            args.restore.as_deref(),
            args.restore_all,
            args.to.as_deref(),
            args.rename_on_conflict,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    if args.quarantine.is_some() || args.quarantine_all {
        return cmd_trash_to_quarantine(
            config_path,
            args.quarantine.as_deref(),
            args.quarantine_all,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    if args.delete.is_some() || args.clean {
        return cmd_trash_purge(
            config_path,
            args.delete.as_deref(),
            args.clean,
            args.expired,
            args.dry_run,
            args.yes,
            quiet,
            format,
        );
    }
    cmd_trash_list(config_path, args.expired, args.limit, format)
}

fn cmd_trash_list(
    config_path: &Path,
    expired_only: bool,
    limit: usize,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id);
    let now = Utc::now().to_rfc3339();
    let summary = db.trash_summary(&now)?;
    let items = db.list_trash_for_display(
        true,
        expired_only,
        &now,
        (limit > 0).then_some(limit),
    )?;
    let report = TrashListReport {
        expired_only,
        retention_days: cfg.trash.retention_days,
        auto_clean: cfg.trash.auto_clean,
        summary,
        items,
    };

    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        OutputFormat::Jsonl => {
            for item in &report.items {
                println!("{}", serde_json::to_string(item)?);
            }
        }
        OutputFormat::Text => {
            if report.items.is_empty() {
                if expired_only {
                    println!("No expired files in trash.");
                } else {
                    println!("Trash is empty.");
                }
                return Ok(());
            }
            let mut pager = ui::Pager::new();
            pager.line(format!(
                "{}: {} file(s) ({})",
                ui::header("Trash"),
                ui::accent(&report.summary.trashed_count.to_string()),
                ui::accent(&human_bytes(report.summary.trashed_bytes)),
            ))?;
            pager.line(ui::dim(&format!(
                "  expired={} ({})  last_copy={}  retention={}d  auto_clean={}",
                report.summary.expired_count,
                human_bytes(report.summary.expired_bytes),
                report.summary.last_copy_count,
                report.retention_days,
                report.auto_clean
            )))?;
            if report.summary.expired_count > 0 {
                pager.line(format!(
                    "  {} 保持期限超過のファイルが {} 件（{}）あります → `wingpv trash --clean --expired -n` で確認できます",
                    ui::badge("!"),
                    report.summary.expired_count,
                    human_bytes(report.summary.expired_bytes)
                ))?;
            }
            for r in &report.items {
                let is_exp = r
                    .expires_at
                    .as_deref()
                    .map(|e| e <= now.as_str())
                    .unwrap_or(false);
                let mut tags = Vec::new();
                if is_exp {
                    tags.push(ui::badge("EXPIRED"));
                }
                if r.is_last_copy {
                    tags.push(ui::badge("LAST-COPY"));
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" {}", tags.join(" "))
                };
                let exp_str = r
                    .expires_at
                    .as_deref()
                    .map(|e| e.get(..10).unwrap_or(e))
                    .unwrap_or("none");
                if !pager.line(format!(
                    "  - {} {}{}",
                    ui::accent(&format!("#{}", r.id)),
                    ui::badge(&r.reason),
                    tag_str
                ))? {
                    break;
                }
                if !pager.line(format!(
                    "      {} {}",
                    ui::path(&fmt_vault_path(&r.orig_storage_id, &r.orig_rel_path)),
                    ui::dim(&format!(
                        "({}, expires={})",
                        human_bytes(r.byte_size.max(0) as u64),
                        exp_str
                    )),
                ))? {
                    break;
                }
                if !pager.line(ui::dim(&format!("      -> {}", r.trash_path)))? {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn cmd_trash_put(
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

    let mut db = if args.dry_run {
        Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id)
    } else {
        let db = Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id);
        db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
        db
    };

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
                report.would_apply += 1;
                report.total_bytes += sz;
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
                report.succeeded += 1;
                report.total_bytes += sz;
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

#[allow(clippy::too_many_arguments)]
fn cmd_trash_restore(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    to_dest: Option<&str>,
    rename_on_conflict: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let parsed_to = to_dest
        .map(|raw| parse_restore_to_spec(raw, &cfg))
        .transpose()?;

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
        let prompt = match to_dest {
            Some(dest) => format!(
                "ゴミ箱のファイル {} 件（{}）を指定先 `{dest}` へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
            None => format!(
                "ゴミ箱のファイル {} 件（{}）を元の場所へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
        };
        if !ux::confirm_yes_no(&prompt)? {
            println!("復元をキャンセルしました。");
            return Ok(());
        }
    }

    let storage_map: HashMap<&str, &StorageConfig> =
        cfg.storages.iter().map(|s| (s.id.as_str(), s)).collect();
    let multi_target = all || targets.len() > 1;
    let multi_storage = targets
        .iter()
        .map(|r| r.orig_storage_id.as_str())
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let mut reserved_paths: HashSet<PathBuf> = HashSet::new();
    let op_group_id = format!("trash-restore-{}", Utc::now().timestamp_millis());
    let mut report = TrashActionReport {
        action: "restore".into(),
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

    let pb = if dry_run || quiet || targets.is_empty() {
        ProgressBar::hidden()
    } else {
        let bar = ProgressBar::with_draw_target(
            Some(targets.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} {msg} [{pos}/{len}] ({elapsed_precise})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        bar.set_message("ゴミ箱から復元中...");
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar
    };

    for rec in targets {
        pb.inc(1);
        let sz = rec.byte_size.max(0) as u64;
        let resolved = match resolve_single_restore_dest(
            &db,
            &storage_map,
            &rec.orig_storage_id,
            &rec.orig_rel_path,
            parsed_to.as_ref(),
            multi_target,
            multi_storage,
            rename_on_conflict,
            &mut reserved_paths,
        ) {
            Ok(r) => r,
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
                continue;
            }
        };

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
        let algo = parse_hash_algo_str(&rec.hash_algo);
        let dest_detail = if resolved.is_alternate_dest {
            let mut note = format!("-> {}", resolved.display_label());
            if resolved.vault_target.is_none() {
                note.push_str(" (external)");
            }
            if resolved.conflict_renamed {
                note.push_str(" (renamed on conflict)");
            }
            Some(note)
        } else {
            None
        };

        if dry_run {
            match move_file_to_hidden_box(
                &src_trash,
                &resolved.abs_path,
                algo,
                &rec.hash_hex,
                true,
            ) {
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
                        status: "would_restore".into(),
                        detail: dest_detail,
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

        let (dst_storage_id, dst_rel_path) = match &resolved.vault_target {
            Some((st_id, rel)) => (Some(st_id.clone()), Some(rel.clone())),
            None => (None, Some(resolved.abs_path.to_string_lossy().into_owned())),
        };
        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::TrashRestore,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: rec.file_id,
            src_storage_id: Some(rec.orig_storage_id.clone()),
            src_rel_path: Some(rec.trash_path.clone()),
            dst_storage_id,
            dst_rel_path,
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: None,
        })?;

        match move_file_to_hidden_box(
            &src_trash,
            &resolved.abs_path,
            algo,
            &rec.hash_hex,
            false,
        ) {
            Ok(_) => {
                let commit_mode = if !resolved.is_alternate_dest {
                    RestoreCommitMode::Original
                } else if let Some((dst_st, dst_rel)) = &resolved.vault_target {
                    RestoreCommitMode::VaultPath(build_vault_restore_dest(
                        dst_st,
                        dst_rel,
                        &resolved.abs_path,
                        rec.byte_size,
                    ))
                } else {
                    RestoreCommitMode::External
                };
                let restored_fid = db.commit_trash_restore_ex(rec.id, &commit_mode, Some(jid))?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: restored_fid.or(rec.file_id),
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "restored".into(),
                    detail: dest_detail,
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
    pb.finish_and_clear();

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}

#[allow(clippy::too_many_arguments)]
fn cmd_trash_purge(
    config_path: &Path,
    delete_spec: Option<&str>,
    clean: bool,
    expired_only: bool,
    dry_run: bool,
    yes: bool,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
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
    let targets = if let Some(spec) = delete_spec {
        let ids = parse_id_spec(spec)?;
        let mut selected = Vec::with_capacity(ids.len());
        for tid in ids {
            match db.get_trash_record(tid)? {
                Some(r) if r.status == "trashed" => selected.push(r),
                Some(r) => anyhow::bail!("trash record #{tid} is already '{}'", r.status),
                None => anyhow::bail!("trash record #{tid} not found"),
            }
        }
        selected
    } else if clean {
        db.list_trash_records(true, expired_only, &now, None)?
    } else {
        Vec::new()
    };

    let last_copy_count = targets.iter().filter(|r| r.is_last_copy).count();
    let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let scope = if expired_only {
            "保持期限超過のゴミ箱ファイル"
        } else {
            "ゴミ箱ファイル"
        };
        let warn = if last_copy_count > 0 {
            format!("（うち LAST COPY {last_copy_count} 件を含む）")
        } else {
            String::new()
        };
        if !ux::confirm_yes_no(&format!(
            "{scope} {} 件（{}）{}をディスクと DB から完全削除しますか？（取り消し不可）",
            targets.len(),
            human_bytes(total_bytes),
            warn
        ))? {
            println!("完全削除をキャンセルしました。");
            return Ok(());
        }
    }

    let op_group_id = format!("trash-delete-{}", Utc::now().timestamp_millis());
    let mut report = TrashActionReport {
        action: if clean {
            if expired_only {
                "clean-expired".into()
            } else {
                "clean".into()
            }
        } else {
            "delete".into()
        },
        dry_run,
        matched: targets.len(),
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

    let pb = if dry_run || quiet || targets.is_empty() {
        ProgressBar::hidden()
    } else {
        let bar = ProgressBar::with_draw_target(
            Some(targets.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        bar.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} {msg} [{pos}/{len}] ({elapsed_precise})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        bar.set_message("ゴミ箱ファイルを完全削除中...");
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        bar
    };

    for rec in targets {
        pb.inc(1);
        let sz = rec.byte_size.max(0) as u64;
        if dry_run {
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
                status: "would_delete".into(),
                detail: Some(rec.trash_path),
            });
            continue;
        }

        let trash_path = PathBuf::from(&rec.trash_path);
        // Symlink guard before deleting
        if let Ok(meta) = std::fs::symlink_metadata(&trash_path) {
            if meta.file_type().is_symlink() {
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
                    detail: Some(format!(
                        "refusing to delete symlink at {} (Fail Closed)",
                        trash_path.display()
                    )),
                });
                continue;
            }
        }

        let jid = db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::TrashDelete,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: rec.file_id,
            src_storage_id: Some(rec.orig_storage_id.clone()),
            src_rel_path: Some(rec.trash_path.clone()),
            dst_storage_id: None,
            dst_rel_path: None,
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: (!rec.hash_hex.is_empty()).then_some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: rec.is_last_copy.then(|| "last_copy_deleted".to_string()),
        })?;

        let remove_res = if trash_path.exists() {
            std::fs::remove_file(&trash_path)
        } else {
            Ok(())
        };

        match remove_res {
            Ok(()) => {
                let (oa, oc) = db.commit_trash_permanent_delete(rec.id, Some(jid))?;
                report.succeeded += 1;
                report.total_bytes += sz;
                report.deleted_orphan_assets += oa;
                report.deleted_orphan_contents += oc;
                report.items.push(TrashActionItemResult {
                    trash_record_id: Some(rec.id),
                    quarantine_record_id: None,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    storage_id: rec.orig_storage_id,
                    rel_path: rec.orig_rel_path,
                    byte_size: sz,
                    is_last_copy: rec.is_last_copy,
                    status: "deleted".into(),
                    detail: None,
                });
            }
            Err(err) => {
                let msg = format!("failed to remove {}: {err}", trash_path.display());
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
    pb.finish_and_clear();

    if report.succeeded > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    print_trash_action_report(&report, format)
}
