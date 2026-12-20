use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result};
use wing_photovault_core::copy::safe_join_rel_path;
use wing_photovault_core::model::{BackupMode, StorageTier};

use super::batch::cmd_resolve_conflict_batch;
use super::execute::{
    build_renamed_rel_path, execute_conflict_rename_pair, execute_conflict_use_backup_pair,
    existing_file, quarantine_root,
};
use super::report::{print_resolve_conflict_report, ResolveConflictReport};
use super::selection::is_prefix;
use crate::cli::{OutputFormat, ResolveConflictArgs, ResolveConflictMode};
use crate::common::{
    catalog, fmt_vault_path, format_resolution, human_bytes, load_config_or_default,
    refresh_summaries_with_spinner, start_spinner,
};
use crate::storage_guard::{guard_storage, StoragePolicy};

pub(crate) fn cmd_resolve_conflict(
    config_path: &Path,
    args: &ResolveConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let path_is_wildcard = args.path.as_deref().is_some_and(is_prefix);
    if args.all || args.path_prefix.is_some() || path_is_wildcard {
        return cmd_resolve_conflict_batch(config_path, args, quiet, format);
    }

    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let mut db = catalog::preview_or_open(&cfg, args.dry_run)?;

    // 1. Resolve target (src_storage, src_rel_path, dst_storage, dst_rel_path, failed_journal_id)
    let (src_storage_id, src_rel_path, dst_storage_id, dst_rel_path, failed_journal_id) =
        if let Some(jid) = args.journal_id {
            let row = db
                .get_journal_entry(jid)?
                .with_context(|| format!("journal entry #{jid} not found"))?;
            let src_st = args
                .storage
                .clone()
                .or(row.src_storage_id.clone())
                .with_context(|| format!("journal entry #{jid} has no src_storage_id"))?;
            let src_rel = args
                .path
                .clone()
                .or(row.src_rel_path.clone())
                .with_context(|| format!("journal entry #{jid} has no src_rel_path"))?;
            let dst_st = args.from.clone().or(row.dst_storage_id.clone());
            let dst_rel = row.dst_rel_path.clone().or_else(|| Some(src_rel.clone()));
            (src_st, src_rel, dst_st, dst_rel, Some(jid))
        } else {
            let src_st = args
                .storage
                .clone()
                .context("either --journal-id or <storage:path> target must be provided")?;
            let src_rel = args
                .path
                .clone()
                .context("either --journal-id or <storage:path> target must be provided")?;
            let dst_st = args.from.clone();
            let dst_rel = Some(src_rel.clone());
            (src_st, src_rel, dst_st, dst_rel, None)
        };

    // 2. Fail Closed: validate managed source storage (NEVER mutate read_only / external / backup)
    let src_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == src_storage_id)
        .with_context(|| format!("source storage '{}' not found in config", src_storage_id))?;
    guard_storage(&db, src_storage, StoragePolicy::ConflictTarget, "source")?;

    let src_detail = db
        .get_file_conflict_detail(&src_storage_id, &src_rel_path)?
        .with_context(|| {
            format!("source file '{src_storage_id}:{src_rel_path}' not found in catalog")
        })?;
    if src_detail.presence != "present" {
        anyhow::bail!(
            "source file '{src_storage_id}:{src_rel_path}' is not present in catalog (presence={})",
            src_detail.presence
        );
    }
    let src_abs = existing_file(&src_storage.root, &src_rel_path, "source")?;

    let src_res = format_resolution(src_detail.width, src_detail.height);

    match args.mode {
        ResolveConflictMode::UseBackup => {
            let dst_st_id = match dst_storage_id {
                Some(id) => id,
                None => {
                    let mut candidates: Vec<String> = Vec::new();
                    for s in &cfg.storages {
                        if s.id == src_storage_id
                            || (s.tier != StorageTier::Backup && s.backup_mode == BackupMode::None)
                        {
                            continue;
                        }
                        if let Some(d) = db.get_file_conflict_detail(&s.id, &src_rel_path)? {
                            if d.presence == "present"
                                && d.content_id.is_some()
                                && d.content_id != src_detail.content_id
                            {
                                candidates.push(s.id.clone());
                            }
                        }
                    }
                    candidates.sort();
                    candidates.dedup();
                    match candidates.len() {
                        1 => candidates.remove(0),
                        0 => anyhow::bail!(
                            "--resolve use-backup requires --backup <backup_storage_id> (no conflicting backup copy found for '{src_storage_id}:{src_rel_path}')"
                        ),
                        _ => anyhow::bail!(
                            "multiple conflicting backup storages found for '{src_storage_id}:{src_rel_path}': {}; specify `--backup <backup_storage_id>`",
                            candidates.join(", ")
                        ),
                    }
                }
            };
            if dst_st_id == src_storage_id {
                anyhow::bail!(
                    "--backup storage '{}' must differ from source storage '{}' (Fail Closed)",
                    dst_st_id,
                    src_storage_id
                );
            }
            let dst_rel = dst_rel_path.unwrap_or_else(|| src_rel_path.clone());
            let dst_storage = cfg
                .storages
                .iter()
                .find(|s| s.id == dst_st_id)
                .with_context(|| format!("backup storage '{}' not found in config", dst_st_id))?;
            guard_storage(&db, dst_storage, StoragePolicy::ReadSource, "backup")?;
            let dst_detail = db
                .get_file_conflict_detail(&dst_st_id, &dst_rel)?
                .with_context(|| {
                    format!("backup file '{dst_st_id}:{dst_rel}' not found in catalog")
                })?;
            if dst_detail.presence != "present" {
                anyhow::bail!(
                    "backup file '{dst_st_id}:{dst_rel}' is not present in catalog (presence={})",
                    dst_detail.presence
                );
            }
            if src_detail.content_id.is_some() && src_detail.content_id == dst_detail.content_id {
                anyhow::bail!(
                    "source '{src_storage_id}:{src_rel_path}' and backup '{dst_st_id}:{dst_rel}' already have identical content; nothing to resolve"
                );
            }
            let dst_abs = existing_file(&dst_storage.root, &dst_rel, "backup")?;
            let quarantine_root = quarantine_root(&cfg, src_storage, args.quarantine_to.as_deref());
            let op_group_id = format!("resolve-conflict-{}", chrono::Utc::now().timestamp_millis());
            let q_rel = format!("{op_group_id}/{src_storage_id}/{src_rel_path}");
            let quarantine_abs = safe_join_rel_path(&quarantine_root, &q_rel, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let dst_res = format_resolution(dst_detail.width, dst_detail.height);

            if args.dry_run {
                let report = ResolveConflictReport {
                    dry_run: true,
                    mode: ResolveConflictMode::UseBackup,
                    src_storage_id: src_storage_id.clone(),
                    src_rel_path: src_rel_path.clone(),
                    src_byte_size: src_detail.byte_size,
                    src_resolution: src_res.clone(),
                    dst_storage_id: Some(dst_st_id.clone()),
                    dst_rel_path: Some(dst_rel.clone()),
                    dst_byte_size: Some(dst_detail.byte_size),
                    dst_resolution: dst_res.clone(),
                    quarantine_path: Some(quarantine_abs.to_string_lossy().into_owned()),
                    quarantine_record_id: None,
                    renamed_rel_path: None,
                    resolved_journal_id: failed_journal_id,
                };
                print_resolve_conflict_report(&report, format)?;
                return Ok(());
            }

            if !args.yes && matches!(format, OutputFormat::Text) {
                println!("=== Resolve Conflict (use-backup) ===");
                println!(
                    "  コピー元 (バックアップ): {} ({}, {})",
                    fmt_vault_path(&dst_st_id, &dst_rel),
                    human_bytes(dst_detail.byte_size.max(0) as u64),
                    dst_res.as_deref().unwrap_or("-")
                );
                println!(
                    "  置換対象 (上書き先)    : {} ({}, {})",
                    fmt_vault_path(&src_storage_id, &src_rel_path),
                    human_bytes(src_detail.byte_size.max(0) as u64),
                    src_res.as_deref().unwrap_or("-")
                );
                println!("  旧ファイル退避先       : {}", quarantine_abs.display());
                print!("\n旧ファイルを隔離退避し、バックアップ原本で差し替えますか？ [y/N]: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("キャンセルしました。変更は行っていません。");
                    return Ok(());
                }
            }

            let sp = start_spinner(quiet, "元ファイルとバックアップ原本のハッシュを検証中...");
            let qrec_res = execute_conflict_use_backup_pair(
                &mut db,
                &cfg.host.id,
                cfg.hash.algorithm,
                &op_group_id,
                &src_storage_id,
                &src_rel_path,
                &src_abs,
                &src_detail,
                &dst_st_id,
                &dst_rel,
                &dst_abs,
                &dst_detail,
                &quarantine_abs,
                failed_journal_id,
                Some(&sp),
            );
            sp.finish_and_clear();
            let qrec_id = qrec_res?;
            refresh_summaries_with_spinner(&db, quiet);

            let report = ResolveConflictReport {
                dry_run: false,
                mode: ResolveConflictMode::UseBackup,
                src_storage_id,
                src_rel_path,
                src_byte_size: src_detail.byte_size,
                src_resolution: src_res,
                dst_storage_id: Some(dst_st_id),
                dst_rel_path: Some(dst_rel),
                dst_byte_size: Some(dst_detail.byte_size),
                dst_resolution: dst_res,
                quarantine_path: Some(quarantine_abs.to_string_lossy().into_owned()),
                quarantine_record_id: Some(qrec_id),
                renamed_rel_path: None,
                resolved_journal_id: failed_journal_id,
            };
            print_resolve_conflict_report(&report, format)?;
        }
        ResolveConflictMode::Rename => {
            let (new_rel_path, new_file_name, new_file_stem) =
                build_renamed_rel_path(&src_rel_path, &args.suffix)?;
            let new_abs = safe_join_rel_path(&src_storage.root, &new_rel_path, false)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if new_abs.exists() {
                anyhow::bail!(
                    "refusing to rename: destination already exists on disk: {} (Safety Invariant #2)",
                    new_abs.display()
                );
            }
            if db
                .get_file_conflict_detail(&src_storage_id, &new_rel_path)?
                .is_some()
            {
                anyhow::bail!(
                    "refusing to rename: destination already exists in catalog: {}:{}",
                    src_storage_id,
                    new_rel_path
                );
            }

            if args.dry_run {
                let report = ResolveConflictReport {
                    dry_run: true,
                    mode: ResolveConflictMode::Rename,
                    src_storage_id,
                    src_rel_path,
                    src_byte_size: src_detail.byte_size,
                    src_resolution: src_res,
                    dst_storage_id,
                    dst_rel_path,
                    dst_byte_size: None,
                    dst_resolution: None,
                    quarantine_path: None,
                    quarantine_record_id: None,
                    renamed_rel_path: Some(new_rel_path),
                    resolved_journal_id: failed_journal_id,
                };
                print_resolve_conflict_report(&report, format)?;
                return Ok(());
            }

            if !args.yes && matches!(format, OutputFormat::Text) {
                println!("=== Resolve Conflict (rename) ===");
                println!(
                    "  リネーム元: {}",
                    fmt_vault_path(&src_storage_id, &src_rel_path)
                );
                println!(
                    "  リネーム先: {}",
                    fmt_vault_path(&src_storage_id, &new_rel_path)
                );
                print!("\n元ファイルをリネームして DB を更新しますか？ [y/N]: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                let ans = line.trim().to_ascii_lowercase();
                if ans != "y" && ans != "yes" {
                    println!("キャンセルしました。変更は行っていません。");
                    return Ok(());
                }
            }

            let op_group_id = format!("resolve-conflict-{}", chrono::Utc::now().timestamp_millis());
            execute_conflict_rename_pair(
                &mut db,
                &cfg.host.id,
                &op_group_id,
                &src_storage_id,
                &src_rel_path,
                &src_abs,
                &src_detail,
                &new_rel_path,
                &new_file_name,
                &new_file_stem,
                &new_abs,
                failed_journal_id,
            )?;
            refresh_summaries_with_spinner(&db, quiet);

            let report = ResolveConflictReport {
                dry_run: false,
                mode: ResolveConflictMode::Rename,
                src_storage_id,
                src_rel_path,
                src_byte_size: src_detail.byte_size,
                src_resolution: src_res,
                dst_storage_id,
                dst_rel_path,
                dst_byte_size: None,
                dst_resolution: None,
                quarantine_path: None,
                quarantine_record_id: None,
                renamed_rel_path: Some(new_rel_path),
                resolved_journal_id: failed_journal_id,
            };
            print_resolve_conflict_report(&report, format)?;
        }
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
            unreachable!("handled by cmd_conflict_remove_src");
        }
    }

    Ok(())
}
