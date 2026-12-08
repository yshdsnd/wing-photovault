use crate::cli::*;
use crate::common::*;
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
    let db = Database::open_read_only(&cfg.general.db_path)?;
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
            println!("Duplicate Groups     : {} (showing {})", report.total_groups, report.returned_groups);
            println!(
                "  - Actionable       : {} groups ({} redundant files, {} reclaimable)",
                report.actionable_groups,
                report.actionable_redundant_files,
                human_bytes(report.reclaimable_bytes.max(0) as u64)
            );
            println!(
                "  - Protected only   : {} groups ({} total redundant files, {} total redundant)",
                report.protected_only_groups,
                report.total_redundant_files,
                human_bytes(report.total_redundant_bytes.max(0) as u64)
            );
            if report.groups.is_empty() {
                if !filter.include_backups && filter.storage_id.is_none() {
                    println!("\nNo actionable managed duplicates found. (Use --include-backups to also inspect within-storage duplicates on read-only/backup storages.)");
                } else {
                    println!("\nNo duplicate files found.");
                }
            } else {
                for (idx, g) in report.groups.iter().enumerate() {
                    let short_hash = &g.hash_hex[..g.hash_hex.len().min(12)];
                    println!(
                        "\n[{}] {} {} x{} ({}:{})  reclaimable={}  redundant={}",
                        idx + 1,
                        g.format,
                        human_bytes(g.byte_size.max(0) as u64),
                        g.total_copies,
                        g.hash_algo,
                        short_hash,
                        human_bytes(g.reclaimable_bytes.max(0) as u64),
                        human_bytes(g.redundant_bytes.max(0) as u64),
                    );
                    for f in &g.files {
                        println!(
                            "  - [{:<9}] ({}/{}) {}",
                            f.recommendation,
                            f.tier,
                            f.access_mode,
                            fmt_vault_path(&f.storage_id, &f.rel_path)
                        );
                    }
                }
            }
        }
    }
    Ok(())
}


