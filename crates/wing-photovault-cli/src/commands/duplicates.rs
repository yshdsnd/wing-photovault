use crate::cli::*;
use crate::common::*;
use crate::ui;
use std::path::Path;

use anyhow::Result;
use wing_photovault_db::{
    Database,
    DuplicateFilter,
};

pub(crate) fn cmd_duplicates(
    config_path: &Path,
    filter: DuplicateFilter,
    quiet: bool,
    format: OutputFormat,
) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    if !cfg.general.db_path.exists() {
        anyhow::bail!("database does not exist: {}", cfg.general.db_path.display());
    }
    let db = Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id);
    let sp = start_spinner(quiet, "重複ファイルグループを集計中...");
    let report = db.find_duplicates(&filter);
    sp.finish_and_clear();
    let report = report?;

    match format {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        OutputFormat::Jsonl => {
            for g in &report.groups {
                println!("{}", serde_json::to_string(g)?);
            }
        }
        OutputFormat::Text => {
            let mut pager = ui::Pager::new();
            pager.line(format!(
                "{} : {} (showing {})",
                ui::header("Duplicate Groups"),
                report.total_groups,
                report.returned_groups
            ))?;
            pager.line(format!(
                "  - {} : {} groups ({} redundant files, {} reclaimable)",
                ui::warn("Actionable"),
                report.actionable_groups,
                report.actionable_redundant_files,
                ui::accent(&human_bytes(report.reclaimable_bytes.max(0) as u64))
            ))?;
            pager.line(ui::dim(&format!(
                "  - Protected only : {} groups ({} total redundant files, {} total redundant)",
                report.protected_only_groups,
                report.total_redundant_files,
                human_bytes(report.total_redundant_bytes.max(0) as u64)
            )))?;
            if report.groups.is_empty() {
                if !filter.include_backups && filter.storage_id.is_none() {
                    pager.line("\nNo actionable managed duplicates found. (Use --include-backups to also inspect within-storage duplicates on read-only/backup storages.)")?;
                } else {
                    pager.line("\nNo duplicate files found.")?;
                }
            } else {
                for (idx, g) in report.groups.iter().enumerate() {
                    let short_hash = &g.hash_hex[..g.hash_hex.len().min(12)];
                    if !pager.blank()? {
                        break;
                    }
                    if !pager.line(format!(
                        "{} {} {} x{}  reclaimable={}",
                        ui::accent(&format!("[{}]", idx + 1)),
                        ui::section(&g.format),
                        human_bytes(g.byte_size.max(0) as u64),
                        g.total_copies,
                        ui::accent(&human_bytes(g.reclaimable_bytes.max(0) as u64)),
                    ))? {
                        break;
                    }
                    if !pager.line(ui::dim(&format!(
                        "    hash={}:{}  redundant={}",
                        g.hash_algo,
                        short_hash,
                        human_bytes(g.redundant_bytes.max(0) as u64),
                    )))? {
                        break;
                    }
                    for f in &g.files {
                        if !pager.line(format!(
                            "  - {} {} {}",
                            ui::badge_padded(&f.recommendation, 9),
                            ui::path(&fmt_vault_path(&f.storage_id, &f.rel_path)),
                            ui::dim(&format!("({}/{})", f.tier, f.access_mode))
                        ))? {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}


