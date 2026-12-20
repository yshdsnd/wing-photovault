use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;
use wing_photovault_core::config::{Config, StorageConfig};
use wing_photovault_db::{JournalEntryInput, JournalOpType, JournalState};

use crate::cli::OutputFormat;
use crate::common::{catalog, fmt_vault_path, human_bytes, parse_hash_algo_str};
use crate::trash::box_transfer::{
    ensure_distinct_source_and_dest, prepare_verified_copy_restore,
    remove_box_source_after_commit, SourceRemoval,
};
use crate::trash::record_selector::select_active_quarantine_records;
use crate::trash::restore_destination::{parse_restore_to_spec, resolve_single_restore_dest};
use crate::{ui, ux};

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RestoreItemResult {
    pub(crate) quarantine_record_id: i64,
    pub(crate) file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) asset_id: Option<i64>,
    pub(crate) orig_storage_id: String,
    pub(crate) orig_rel_path: String,
    pub(crate) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RestoreReport {
    pub(crate) dry_run: bool,
    pub(crate) restored: u64,
    pub(crate) would_restore: u64,
    pub(crate) errors: u64,
    pub(crate) items: Vec<RestoreItemResult>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_restore(
    config_path: &Path,
    spec: Option<&str>,
    all: bool,
    to_dest: Option<&str>,
    rename_on_conflict: bool,
    dry_run: bool,
    yes: bool,
    format: OutputFormat,
) -> Result<()> {
    if spec.is_none() && !all {
        anyhow::bail!("specify quarantine record ID(s) (`--restore <SPEC>`, e.g. `12` or `1-5,10`) or `--restore-all`");
    }
    let cfg = Config::load(config_path)
        .with_context(|| format!("failed to load config: {}", config_path.display()))?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }

    let parsed_to = to_dest
        .map(|raw| parse_restore_to_spec(raw, &cfg))
        .transpose()?;

    let mut db = catalog::preview_or_register_host(&cfg, dry_run)?;

    let targets = select_active_quarantine_records(&db, spec, all)?;

    if !dry_run && !yes && !targets.is_empty() && matches!(format, OutputFormat::Text) {
        let total_bytes: u64 = targets.iter().map(|r| r.byte_size.max(0) as u64).sum();
        let prompt = match to_dest {
            Some(dest) => format!(
                "隔離中のファイル {} 件（{}）を指定先 `{dest}` へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
            None => format!(
                "隔離中のファイル {} 件（{}）を元の場所へ復元しますか？",
                targets.len(),
                human_bytes(total_bytes)
            ),
        };
        if !ux::confirm_yes_no(&prompt)? {
            println!("復元をキャンセルしました。");
            return Ok(());
        }
    }

    let storage_map: std::collections::HashMap<&str, &StorageConfig> = cfg
        .storages
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let multi_target = all || targets.len() > 1;
    let multi_storage = targets
        .iter()
        .map(|r| r.orig_storage_id.as_str())
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let mut reserved_paths: HashSet<PathBuf> = HashSet::new();
    let op_group_id = format!("restore-{}", chrono::Utc::now().timestamp_millis());
    let mut report = RestoreReport {
        dry_run,
        restored: 0,
        would_restore: 0,
        errors: 0,
        items: Vec::new(),
    };

    for rec in targets {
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
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "error".into(),
                    detail: Some(err.to_string()),
                });
                continue;
            }
        };

        let q_path = PathBuf::from(&rec.quarantine_path);
        if let Err(err) = ensure_distinct_source_and_dest(&q_path, &resolved.abs_path) {
            report.errors += 1;
            report.items.push(RestoreItemResult {
                quarantine_record_id: rec.id,
                file_id: rec.file_id,
                asset_id: rec.asset_id,
                orig_storage_id: rec.orig_storage_id,
                orig_rel_path: rec.orig_rel_path,
                status: "error".into(),
                detail: Some(err.to_string()),
            });
            continue;
        }
        let algo = parse_hash_algo_str(&rec.hash_algo);
        let dest_detail = resolved.detail_note();

        if dry_run {
            match prepare_verified_copy_restore(
                &q_path,
                &resolved.abs_path,
                algo,
                &rec.hash_hex,
                true,
            ) {
                Ok(_) => {
                    report.would_restore += 1;
                    report.items.push(RestoreItemResult {
                        quarantine_record_id: rec.id,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        orig_storage_id: rec.orig_storage_id,
                        orig_rel_path: rec.orig_rel_path,
                        status: "would_restore".into(),
                        detail: dest_detail,
                    });
                }
                Err(err) => {
                    report.errors += 1;
                    report.items.push(RestoreItemResult {
                        quarantine_record_id: rec.id,
                        file_id: rec.file_id,
                        asset_id: rec.asset_id,
                        orig_storage_id: rec.orig_storage_id,
                        orig_rel_path: rec.orig_rel_path,
                        status: "error".into(),
                        detail: Some(err.to_string()),
                    });
                }
            }
            continue;
        }

        let (dst_storage_id, dst_rel_path) = resolved.journal_dst_fields();
        let journal_id = Some(db.insert_journal_entry(&JournalEntryInput {
            op_group_id: op_group_id.clone(),
            op_type: JournalOpType::Restore,
            state: JournalState::Planned,
            host_id: Some(cfg.host.id.clone()),
            asset_id: rec.asset_id,
            file_id: Some(rec.file_id),
            src_storage_id: None,
            src_rel_path: Some(rec.quarantine_path.clone()),
            dst_storage_id,
            dst_rel_path,
            expected_algo: Some(rec.hash_algo.clone()),
            expected_hash: Some(rec.hash_hex.clone()),
            actual_hash: None,
            byte_size: Some(rec.byte_size),
            error_message: None,
        })?);

        match prepare_verified_copy_restore(
            &q_path,
            &resolved.abs_path,
            algo,
            &rec.hash_hex,
            false,
        ) {
            Ok(_) => {
                if let Some(jid) = journal_id {
                    db.update_journal_state(jid, JournalState::Verified, Some(&rec.hash_hex), None)?;
                }
                let commit_mode = resolved.commit_mode(rec.byte_size);
                let restored_fid =
                    db.commit_quarantine_restore_ex(rec.id, &commit_mode, journal_id)?;
                let final_detail = match remove_box_source_after_commit(&q_path, &resolved.abs_path)
                {
                    SourceRemoval::Retained(rem_err) => {
                        let warn_note = format!(
                            "restored, but quarantined source remained on disk ({}): {rem_err}",
                            q_path.display()
                        );
                        Some(match dest_detail {
                            Some(d) => format!("{d}; {warn_note}"),
                            None => warn_note,
                        })
                    }
                    _ => dest_detail,
                };
                report.restored += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: restored_fid.unwrap_or(rec.file_id),
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "restored".into(),
                    detail: final_detail,
                });
            }
            Err(err) => {
                let msg = err.to_string();
                if let Some(jid) = journal_id {
                    db.update_journal_state(jid, JournalState::Failed, None, Some(&msg))?;
                }
                report.errors += 1;
                report.items.push(RestoreItemResult {
                    quarantine_record_id: rec.id,
                    file_id: rec.file_id,
                    asset_id: rec.asset_id,
                    orig_storage_id: rec.orig_storage_id,
                    orig_rel_path: rec.orig_rel_path,
                    status: "error".into(),
                    detail: Some(msg),
                });
            }
        }
    }

    match format {
        OutputFormat::Json => crate::common::print_json(&report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            let prefix = if report.dry_run {
                format!("{} ", ui::badge("dry-run"))
            } else {
                String::new()
            };
            pager.line(format!(
                "{prefix}{}: restored={}  would_restore={}  errors={}",
                ui::header("Restore"),
                report.restored,
                report.would_restore,
                report.errors
            ))?;
            for item in &report.items {
                let asset_disp = item
                    .asset_id
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| "-".to_string());
                if !pager.line(format!(
                    "  - {} {} -> {} {}",
                    ui::badge_padded(&item.status, 13),
                    ui::accent(&format!("q#{}", item.quarantine_record_id)),
                    ui::path(&fmt_vault_path(&item.orig_storage_id, &item.orig_rel_path)),
                    ui::dim(&format!("(asset={asset_disp})"))
                ))? {
                    break;
                }
                if let Some(detail) = item.detail.as_deref() {
                    if !pager.line(ui::dim(&format!("      — {detail}")))? {
                        break;
                    }
                }
            }
        }
    }

    if !report.dry_run && report.errors > 0 {
        anyhow::bail!(
            "quarantine restore finished with {} error(s) (see report above)",
            report.errors
        );
    }

    Ok(())
}
