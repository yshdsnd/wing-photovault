use std::path::Path;

use anyhow::{Context, Result};
use chrono::Utc;
use wing_photovault_core::config::Config;

use super::report::TrashListReport;
use crate::cli::OutputFormat;
use crate::common::{catalog, fmt_vault_path, human_bytes};
use crate::ui;

pub(super) fn cmd_trash_list(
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
    let db = catalog::preview(&cfg)?;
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
        OutputFormat::Json => crate::common::print_json(&report)?,
        OutputFormat::Jsonl => crate::common::print_json_lines(&report.items)?,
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
