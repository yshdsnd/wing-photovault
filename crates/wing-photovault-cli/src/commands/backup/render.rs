use anyhow::Result;

use crate::cli::OutputFormat;
use crate::common::{fmt_vault_path, human_bytes};
use crate::ui;

use super::restore::BackupRestoreReport;
use super::sync::{SyncBackupItemResult, SyncBackupReport};

pub(super) fn render_sync_backup_report(
    report: &SyncBackupReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            let prefix = if report.dry_run {
                format!("{} ", ui::badge("dry-run"))
            } else {
                String::new()
            };
            let secs = (report.elapsed_ms as f64 / 1000.0).max(0.001);
            let avg_mbps = (report.bytes_copied as f64 / (1024.0 * 1024.0)) / secs;
            pager.line(format!(
                "{prefix}{} -> [{}] {}",
                ui::header("Backup"),
                ui::path(&report.dst_storage_id),
                ui::dim(&format!(
                    "(domain={}, {:.2}s, {:.1} MB/s, {})",
                    report.dst_failure_domain,
                    report.elapsed_ms as f64 / 1000.0,
                    avg_mbps,
                    human_bytes(report.bytes_copied)
                ))
            ))?;
            pager.line(ui::dim(&format!(
                "  candidates={}  copied={}  would_copy={}  skipped={}  offline={}  conflicts={}  errors={}",
                report.candidates,
                report.copied,
                report.would_copy,
                report.skipped_identical,
                report.skipped_source_offline,
                report.conflicts,
                report.errors,
            )))?;
            let issues: Vec<&SyncBackupItemResult> = report
                .items
                .iter()
                .filter(|i| i.status == "conflict" || i.status == "error")
                .collect();
            if !issues.is_empty() {
                pager.line(ui::err(&format!("Conflicts / Errors ({}):", issues.len())))?;
                for item in &issues {
                    if !pager.line(format!(
                        "  - {} {}",
                        ui::badge(&item.status),
                        ui::path(&fmt_vault_path(&item.src_storage_id, &item.rel_path)),
                    ))? {
                        break;
                    }
                    if !pager.line(ui::dim(&format!("      -> {}", report.dst_storage_id)))? {
                        break;
                    }
                    if let Some(d) = item.detail.as_deref() {
                        if let Some((reason, diff)) = d.split_once(" | ") {
                            if !pager.line(ui::err(&format!("      reason: {reason}")))? {
                                break;
                            }
                            if let Some((src_info, dst_info)) = diff.split_once(" vs ") {
                                if !pager.line(ui::dim(&format!(
                                    "      src   : {}",
                                    src_info.trim_start_matches("src=")
                                )))? {
                                    break;
                                }
                                if !pager.line(ui::dim(&format!(
                                    "      dst   : {}",
                                    dst_info.trim_start_matches("dst=")
                                )))? {
                                    break;
                                }
                            } else if !pager.line(ui::dim(&format!("      detail: {diff}")))? {
                                break;
                            }
                        } else if !pager.line(ui::dim(&format!("      detail: {d}")))? {
                            break;
                        }
                    }
                }
            }
            let others: Vec<&SyncBackupItemResult> = report
                .items
                .iter()
                .filter(|i| i.status != "conflict" && i.status != "error")
                .collect();
            for item in others.iter().take(30) {
                if !pager.line(format!(
                    "  - {} {}",
                    ui::badge_padded(&item.status, 17),
                    ui::path(&fmt_vault_path(&item.src_storage_id, &item.rel_path)),
                ))? {
                    break;
                }
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                if !pager.line(ui::dim(&format!(
                    "      -> {}{}",
                    report.dst_storage_id, detail
                )))? {
                    break;
                }
            }
            if others.len() > 30 {
                pager.line(ui::dim(&format!(
                    "  ... and {} more item(s)",
                    others.len() - 30
                )))?;
            }
        }
    }
    Ok(())
}

pub(super) fn render_backup_restore_report(
    report: &BackupRestoreReport,
    format: OutputFormat,
) -> Result<()> {
    match format {
        OutputFormat::Json => crate::common::print_json(report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
        OutputFormat::Text => {
            let prefix = if report.dry_run { "[dry-run] " } else { "" };
            println!(
                "{prefix}Backup Restore [{}] -> [{}]: candidates={} restored={} would_restore={} skipped_identical={} conflicts={} errors={} bytes={}",
                report.backup_storage_id,
                report.dst_storage_id,
                report.candidates,
                report.restored,
                report.would_restore,
                report.skipped_identical,
                report.conflicts,
                report.errors,
                human_bytes(report.bytes_restored)
            );
            for item in report.items.iter().take(50) {
                let detail = item
                    .detail
                    .as_deref()
                    .map(|d| format!(" — {d}"))
                    .unwrap_or_default();
                let asset_disp = item
                    .asset_id
                    .map(|id| format!("#{id}"))
                    .unwrap_or_else(|| "-".to_string());
                println!(
                    "  - [{:<17}] {} ({}, asset={}){}",
                    item.status,
                    item.rel_path,
                    human_bytes(item.byte_size),
                    asset_disp,
                    detail
                );
            }
            if report.items.len() > 50 {
                println!("  ... and {} more", report.items.len() - 50);
            }
        }
    }
    Ok(())
}
