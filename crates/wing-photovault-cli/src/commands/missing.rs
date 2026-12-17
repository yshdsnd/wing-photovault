use crate::cli::*;
use crate::common::*;
use crate::ui;
use std::path::Path;

use anyhow::Result;
use wing_photovault_db::{
    Database, PruneMissingFilter,
};

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_prune_missing(
    config_path: &Path,
    storage_id: Option<String>,
    path_prefix: Option<String>,
    path_contains: Option<String>,
    path_regex: Option<String>,
    max_delete: Option<usize>,
    sample_limit: Option<usize>,
    dry_run: bool,
    list_mode: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let mut db = if dry_run {
        Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id)
    } else {
        Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id)
    };
    let report = db.prune_missing(
        &PruneMissingFilter {
            storage_id,
            path_prefix,
            path_contains,
            path_regex,
            max_delete,
            sample_limit,
        },
        dry_run,
    )?;
    if !dry_run && report.deleted_files > 0 {
        refresh_summaries_with_spinner(&db, false);
    }

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&report)?);
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            if list_mode {
                pager.line(format!(
                    "{}: {} {}",
                    ui::header("Missing file records"),
                    ui::accent(&report.matched_files.to_string()),
                    ui::dim(&format!("(skipped_quarantined={})", report.skipped_quarantined))
                ))?;
            } else if report.dry_run {
                pager.line(format!(
                    "{} Matched {} missing file record(s) eligible to prune {}",
                    ui::badge("dry-run"),
                    ui::accent(&report.matched_files.to_string()),
                    ui::dim(&format!("(skipped_quarantined={})", report.skipped_quarantined))
                ))?;
            } else {
                pager.line(format!(
                    "{} {} missing file record(s)",
                    ui::ok("Pruned"),
                    ui::accent(&report.deleted_files.to_string()),
                ))?;
                pager.line(ui::dim(&format!(
                    "  orphan assets removed={}  orphan contents removed={}  skipped_quarantined={}",
                    report.deleted_orphan_assets,
                    report.deleted_orphan_contents,
                    report.skipped_quarantined
                )))?;
            }
            if !report.sample_paths.is_empty() {
                let heading = if list_mode || report.dry_run {
                    "Sample matching paths:"
                } else {
                    "Sample pruned paths:"
                };
                pager.line(ui::section(heading))?;
                for p in &report.sample_paths {
                    if !pager.line(format!("  - {}", ui::path(p)))? {
                        return Ok(());
                    }
                }
                if (report.sample_paths.len() as u64) < report.matched_files
                    && !pager.line(ui::dim(&format!(
                        "  ... and {} more",
                        report.matched_files - report.sample_paths.len() as u64
                    )))?
                {
                    return Ok(());
                }
            }
            if list_mode && report.matched_files > 0 {
                pager.line(ui::dim(
                    "\nTip: Run `wingpv missing --prune -n` to preview pruning, or `wingpv missing --prune` to remove these catalog entries (never touches disk).",
                ))?;
            }
        }
    }
    Ok(())
}


