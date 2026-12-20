use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_db::{JournalEntryInput, JournalOpType, JournalState};

use super::box_transfer::move_file_to_hidden_box;
use super::record_selector::select_active_trash_records_by_spec;
use super::report::{print_trash_action_report, TrashActionItemResult, TrashActionReport};
use super::restore_destination::{parse_restore_to_spec, resolve_single_restore_dest};
use crate::cli::OutputFormat;
use crate::common::{catalog, human_bytes, parse_hash_algo_str, refresh_summaries_with_spinner};
use crate::ux;

#[allow(clippy::too_many_arguments)]
pub(super) fn cmd_trash_restore(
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

    let mut db = catalog::preview_or_register_host(&cfg, dry_run)?;

    let now = Utc::now().to_rfc3339();
    let targets = if all {
        db.list_trash_records(true, false, &now, None)?
    } else {
        select_active_trash_records_by_spec(&db, spec.unwrap())?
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
        let dest_detail = resolved.detail_note();

        if dry_run {
            match move_file_to_hidden_box(
                &src_trash,
                &resolved.abs_path,
                algo,
                &rec.hash_hex,
                true,
            ) {
                Ok(_) => {
                    report.count_applied_or_planned(sz);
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

        let (dst_storage_id, dst_rel_path) = resolved.journal_dst_fields();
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
                let commit_mode = resolved.commit_mode(rec.byte_size);
                let restored_fid = db.commit_trash_restore_ex(rec.id, &commit_mode, Some(jid))?;
                report.count_applied_or_planned(sz);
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
