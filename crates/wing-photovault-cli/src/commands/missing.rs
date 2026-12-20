use crate::cli::*;
use crate::common::*;
use crate::ui;
use std::path::Path;

use anyhow::Result;
use wing_photovault_db::PruneMissingFilter;

#[allow(clippy::too_many_arguments)]
pub(crate) fn cmd_prune_missing(
    config_path: &Path,
    storage_id: Option<String>,
    path_prefix: Option<String>,
    path_contains: Option<String>,
    path_regex: Option<String>,
    include_unverified: bool,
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
    let mut db = catalog::preview_or_open(&cfg, dry_run)?;
    let report = db.prune_missing(
        &PruneMissingFilter {
            storage_id,
            path_prefix,
            path_contains,
            path_regex,
            include_unverified,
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
            crate::common::print_json(&report)?;
        }
        OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string(&report)?);
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            let label = if dry_run && !list_mode {
                "[dry-run] Missing"
            } else {
                "Missing"
            };
            pager.line(format!(
                "{label}: {}  known copy={}  offline/unverified only={}  no known copy={}",
                report.total_missing, report.known_copy, report.unverified_only, report.no_copy
            ))?;
            pager.line(format!(
                "Eligible={}  selected={}  protected (copy policy)={}  retention/pending={}  {}={}",
                report.matched_files,
                report.selected,
                report.protected_by_copy_policy,
                report.skipped_quarantined,
                ui::ok("pruned"),
                report.deleted_files
            ))?;
            pager.line("Based on catalog observations. Current availability may differ.")?;
            for row in &report.samples {
                let status = row.protection.as_deref().unwrap_or(if row.selected {
                    if dry_run {
                        "eligible"
                    } else {
                        "pruned"
                    }
                } else {
                    "over limit"
                });
                if !pager.line(format!("  {} [{status}]", ui::path(&row.path)))? {
                    return Ok(());
                }
                for (kind, path) in [
                    ("same", &row.same_storage),
                    ("other", &row.other_storage),
                    ("backup", &row.backup),
                ] {
                    if let Some(path) = path {
                        if !pager.line(format!("    {kind}: {}", ui::path(path)))? {
                            return Ok(());
                        }
                    }
                }
                if let Some(path) = &row.offline_or_unverified {
                    let reason = row.unverified_reason.as_deref().unwrap_or("unknown");
                    if !pager.line(format!(
                        "    offline/unverified: {} [{reason}]",
                        ui::path(path)
                    ))? {
                        return Ok(());
                    }
                }
            }
            if report.samples.len() < report.total_missing as usize {
                pager.line(format!(
                    "  ... {} more (use missing --list --limit 0 to list all)",
                    report.total_missing - report.samples.len() as u64
                ))?;
            }
        }
    }
    Ok(())
}
