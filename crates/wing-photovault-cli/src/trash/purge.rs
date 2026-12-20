use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use wing_photovault_core::config::Config;
use wing_photovault_db::{JournalEntryInput, JournalOpType, JournalState};

use super::record_selector::select_active_trash_records_by_spec;
use super::report::{print_trash_action_report, TrashActionItemResult, TrashActionReport};
use crate::cli::OutputFormat;
use crate::common::{catalog, human_bytes, refresh_summaries_with_spinner};
use crate::ux;

#[allow(clippy::too_many_arguments)]
pub(super) fn cmd_trash_purge(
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

    let mut db = catalog::preview_or_register_host(&cfg, dry_run)?;

    let now = Utc::now().to_rfc3339();
    let targets = if let Some(spec) = delete_spec {
        select_active_trash_records_by_spec(&db, spec)?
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
                report.count_applied_or_planned(sz);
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
