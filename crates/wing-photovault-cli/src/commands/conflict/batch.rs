use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use wing_photovault_core::copy::safe_join_rel_path;

use super::execute::{
    build_renamed_rel_path, execute_conflict_rename_pair, execute_conflict_use_backup_pair,
    existing_file, quarantine_root,
};
use super::report::{
    print_resolve_conflict_batch_report, ResolveConflictBatchItem, ResolveConflictBatchReport,
};
use super::selection::normalize_prefix;
use crate::cli::{OutputFormat, ResolveConflictArgs, ResolveConflictMode};
use crate::common::{
    catalog, format_resolution, human_bytes, load_config_or_default,
    refresh_summaries_with_spinner, start_spinner,
};
use crate::storage_guard::{
    check_storage_policy, ensure_storage_online, verify_storage_volume, StoragePolicy,
};

pub(super) fn cmd_resolve_conflict_batch(
    config_path: &Path,
    args: &ResolveConflictArgs,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let src_storage_id = args
        .storage
        .clone()
        .context("batch conflict resolution requires `<storage>` target")?;
    let dst_storage_id = args
        .from
        .clone()
        .context("batch conflict resolution requires `--backup <backup_storage_id>`")?;
    if dst_storage_id == src_storage_id {
        anyhow::bail!(
            "--backup storage '{}' must differ from source storage '{}' (Fail Closed)",
            dst_storage_id,
            src_storage_id
        );
    }

    let effective_prefix: Option<String> = if args.all {
        args.path_prefix.clone()
    } else if let Some(ref p) = args.path_prefix {
        Some(p.clone())
    } else {
        args.path.as_deref().map(normalize_prefix)
    };

    let src_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == src_storage_id)
        .with_context(|| format!("source storage '{}' not found in config", src_storage_id))?;
    check_storage_policy(src_storage, StoragePolicy::ConflictTarget, "source")?;
    ensure_storage_online(src_storage, "source")?;

    let dst_storage = cfg
        .storages
        .iter()
        .find(|s| s.id == dst_storage_id)
        .with_context(|| format!("backup storage '{}' not found in config", dst_storage_id))?;
    ensure_storage_online(dst_storage, "backup")?;

    let quarantine_root: Option<PathBuf> = match args.mode {
        ResolveConflictMode::UseBackup => Some(quarantine_root(
            &cfg,
            src_storage,
            args.quarantine_to.as_deref(),
        )),
        ResolveConflictMode::Rename => None,
        ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
            unreachable!("handled by cmd_conflict_remove_src");
        }
    };

    let mut db = catalog::preview_or_open(&cfg, args.dry_run)?;
    verify_storage_volume(&db, src_storage, "source")?;
    verify_storage_volume(&db, dst_storage, "backup")?;

    let sp = start_spinner(quiet, "同パス内容衝突をカタログから検索中...");
    let pairs = db.list_same_path_conflicts(
        &src_storage_id,
        &dst_storage_id,
        effective_prefix.as_deref(),
    )?;
    sp.finish_and_clear();

    let total_conflicts = pairs.len();
    let mut eligible_pairs = Vec::new();
    let mut skipped_items = Vec::new();

    for (src, dst) in pairs {
        if args.mode == ResolveConflictMode::UseBackup
            && !args.allow_larger_src
            && src.byte_size >= dst.byte_size
        {
            skipped_items.push(ResolveConflictBatchItem {
                rel_path: src.rel_path,
                src_byte_size: src.byte_size,
                dst_byte_size: dst.byte_size,
                src_resolution: format_resolution(src.width, src.height),
                dst_resolution: format_resolution(dst.width, dst.height),
                status: "skipped_src_not_smaller".to_string(),
                detail: Some("src >= dst (pass --allow-larger-src to include)".to_string()),
            });
            continue;
        }
        eligible_pairs.push((src, dst));
    }

    let quarantine_bytes: u64 = if args.mode == ResolveConflictMode::UseBackup {
        eligible_pairs
            .iter()
            .map(|(s, _)| s.byte_size.max(0) as u64)
            .sum()
    } else {
        0
    };
    let restore_bytes: u64 = if args.mode == ResolveConflictMode::UseBackup {
        eligible_pairs
            .iter()
            .map(|(_, d)| d.byte_size.max(0) as u64)
            .sum()
    } else {
        0
    };

    if args.dry_run || eligible_pairs.is_empty() {
        let mut items: Vec<ResolveConflictBatchItem> = eligible_pairs
            .iter()
            .map(|(s, d)| {
                let detail = match args.mode {
                    ResolveConflictMode::UseBackup => None,
                    ResolveConflictMode::Rename => {
                        build_renamed_rel_path(&s.rel_path, &args.suffix)
                            .ok()
                            .map(|(nr, _, _)| format!("-> {nr}"))
                    }
                    ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                        unreachable!("handled by cmd_conflict_remove_src");
                    }
                };
                ResolveConflictBatchItem {
                    rel_path: s.rel_path.clone(),
                    src_byte_size: s.byte_size,
                    dst_byte_size: d.byte_size,
                    src_resolution: format_resolution(s.width, s.height),
                    dst_resolution: format_resolution(d.width, d.height),
                    status: "would_resolve".to_string(),
                    detail,
                }
            })
            .collect();
        items.extend(skipped_items);

        let report = ResolveConflictBatchReport {
            dry_run: args.dry_run,
            mode: args.mode,
            src_storage_id,
            dst_storage_id,
            path_prefix: effective_prefix,
            total_conflicts,
            eligible: eligible_pairs.len(),
            resolved: 0,
            skipped_src_not_smaller: total_conflicts.saturating_sub(eligible_pairs.len()),
            failed: 0,
            quarantine_bytes,
            restore_bytes,
            items,
        };
        print_resolve_conflict_batch_report(
            &report,
            args.limit,
            quarantine_root.is_some(),
            format,
        )?;
        return Ok(());
    }

    if !args.yes && matches!(format, OutputFormat::Text) {
        println!("=== Batch Resolve Conflict ({:?}) ===", args.mode);
        println!(
            "  対象ストレージ : {} <- {}",
            src_storage_id, dst_storage_id
        );
        if let Some(ref pfx) = effective_prefix {
            println!("  パスプレフィックス: {}", pfx);
        }
        println!(
            "  検出衝突件数   : {} 件（実行対象 {} 件 / src>=dst 安全スキップ {} 件）",
            total_conflicts,
            eligible_pairs.len(),
            skipped_items.len()
        );
        if args.mode == ResolveConflictMode::UseBackup {
            println!(
                "  隔離退避容量   : {}  /  原本復元コピー容量: {}",
                human_bytes(quarantine_bytes),
                human_bytes(restore_bytes)
            );
            if let Some(ref qr) = quarantine_root {
                println!("  隔離フォルダ   : {}", qr.display());
            }
        }
        print!(
            "\n{} 件の衝突を一括解決しますか？ [y/N]: ",
            eligible_pairs.len()
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        let ans = line.trim().to_ascii_lowercase();
        if ans != "y" && ans != "yes" {
            println!("キャンセルしました。変更は行っていません。");
            return Ok(());
        }
    }

    let op_group_id = format!(
        "resolve-conflict-batch-{}",
        chrono::Utc::now().timestamp_millis()
    );
    let pb = if quiet {
        ProgressBar::hidden()
    } else {
        let p = ProgressBar::with_draw_target(
            Some(eligible_pairs.len() as u64),
            ProgressDrawTarget::stderr(),
        );
        p.set_style(
            ProgressStyle::with_template(
                "[{elapsed_precise}] conflict {pos}/{len} ({percent}%) {msg}",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        p
    };

    let mut resolved = 0usize;
    let mut failed = 0usize;
    let mut items: Vec<ResolveConflictBatchItem> = Vec::with_capacity(total_conflicts);

    for (src_detail, dst_detail) in eligible_pairs {
        pb.set_message(src_detail.rel_path.clone());
        let res: Result<Option<String>> = (|| {
            let src_abs = existing_file(&src_storage.root, &src_detail.rel_path, "source")?;

            match args.mode {
                ResolveConflictMode::UseBackup => {
                    let dst_abs = existing_file(&dst_storage.root, &dst_detail.rel_path, "backup")?;
                    let q_root = quarantine_root
                        .as_ref()
                        .context("quarantine root missing")?;
                    let q_rel = format!("{op_group_id}/{src_storage_id}/{}", src_detail.rel_path);
                    let quarantine_abs = safe_join_rel_path(q_root, &q_rel, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;

                    let qrec_id = execute_conflict_use_backup_pair(
                        &mut db,
                        &cfg.host.id,
                        cfg.hash.algorithm,
                        &op_group_id,
                        &src_storage_id,
                        &src_detail.rel_path,
                        &src_abs,
                        &src_detail,
                        &dst_storage_id,
                        &dst_detail.rel_path,
                        &dst_abs,
                        &dst_detail,
                        &quarantine_abs,
                        None,
                        None,
                    )?;
                    Ok(Some(format!("quarantine #{qrec_id}")))
                }
                ResolveConflictMode::Rename => {
                    let (new_rel_path, new_file_name, new_file_stem) =
                        build_renamed_rel_path(&src_detail.rel_path, &args.suffix)?;
                    let new_abs = safe_join_rel_path(&src_storage.root, &new_rel_path, false)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if new_abs.exists()
                        || db
                            .get_file_conflict_detail(&src_storage_id, &new_rel_path)?
                            .is_some()
                    {
                        anyhow::bail!("destination already exists: {new_rel_path}");
                    }
                    execute_conflict_rename_pair(
                        &mut db,
                        &cfg.host.id,
                        &op_group_id,
                        &src_storage_id,
                        &src_detail.rel_path,
                        &src_abs,
                        &src_detail,
                        &new_rel_path,
                        &new_file_name,
                        &new_file_stem,
                        &new_abs,
                        None,
                    )?;
                    Ok(Some(format!("-> {new_rel_path}")))
                }
                ResolveConflictMode::Quarantine | ResolveConflictMode::Trash => {
                    unreachable!("handled by cmd_conflict_remove_src");
                }
            }
        })();

        match res {
            Ok(detail) => {
                resolved += 1;
                items.push(ResolveConflictBatchItem {
                    rel_path: src_detail.rel_path,
                    src_byte_size: src_detail.byte_size,
                    dst_byte_size: dst_detail.byte_size,
                    src_resolution: format_resolution(src_detail.width, src_detail.height),
                    dst_resolution: format_resolution(dst_detail.width, dst_detail.height),
                    status: "resolved".to_string(),
                    detail,
                });
            }
            Err(err) => {
                failed += 1;
                items.push(ResolveConflictBatchItem {
                    rel_path: src_detail.rel_path,
                    src_byte_size: src_detail.byte_size,
                    dst_byte_size: dst_detail.byte_size,
                    src_resolution: format_resolution(src_detail.width, src_detail.height),
                    dst_resolution: format_resolution(dst_detail.width, dst_detail.height),
                    status: "failed".to_string(),
                    detail: Some(err.to_string()),
                });
            }
        }
        pb.inc(1);
    }
    pb.finish_and_clear();

    if resolved > 0 {
        refresh_summaries_with_spinner(&db, quiet);
    }

    let skipped_cnt = skipped_items.len();
    items.extend(skipped_items);

    let report = ResolveConflictBatchReport {
        dry_run: false,
        mode: args.mode,
        src_storage_id,
        dst_storage_id,
        path_prefix: effective_prefix,
        total_conflicts,
        eligible: resolved + failed,
        resolved,
        skipped_src_not_smaller: skipped_cnt,
        failed,
        quarantine_bytes,
        restore_bytes,
        items,
    };
    print_resolve_conflict_batch_report(&report, args.limit, quarantine_root.is_some(), format)?;
    Ok(())
}
