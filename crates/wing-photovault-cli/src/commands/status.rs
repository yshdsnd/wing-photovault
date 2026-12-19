use crate::cli::*;
use crate::commands::stats::SummaryCacheLoader;
use crate::common::*;
use std::path::Path;

use anyhow::Result;
use wing_photovault_db::Database;

pub(crate) fn cmd_status(config_path: &Path, quiet: bool, format: OutputFormat) -> Result<()> {
    let cfg = load_config_or_default(config_path)?;
    let db = Database::open_read_only(&cfg.general.db_path)?.with_host(&cfg.host.id);
    let cache = SummaryCacheLoader {
        db: &db,
        db_path: &cfg.general.db_path,
        db_gen: db.catalog_generation().unwrap_or(0),
        no_cache: false,
        quiet,
    };
    let mut st = cache.load_or_compute("status", "ステータス", || db.status_uncached())?;

    db.refresh_storage_observations(&mut st.storages, &cfg.host.id)?;
    match format {
        OutputFormat::Jsonl => println!("{}", serde_json::to_string(&st)?),
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&st)?);
        }
        OutputFormat::Text => {
            println!("Schema version : v{}", st.schema_version);
            println!("Assets         : {}", st.total_assets);
            println!("Contents       : {}", st.total_contents);
            println!(
                "Present files  : {} ({})",
                st.total_present_files,
                human_bytes(st.total_present_bytes.max(0) as u64)
            );
            println!("Missing files  : {}", st.total_missing_files);
            println!("\nStorages:");
            for s in &st.storages {
                println!(
                    "  - {:<18} [{:<7} / {:<4} / {:<9} / {:<7}] prio={:<3} present={:<7} missing={:<5} size={:<10} domain={} root={}",
                    s.storage_id,
                    s.tier,
                    s.media_type,
                    s.access_mode,
                    s.status,
                    s.priority,
                    s.present_files,
                    s.missing_files,
                    human_bytes(s.total_bytes.max(0) as u64),
                    s.failure_domain.as_deref().unwrap_or("-"),
                    s.root_path
                );
            }
        }
    }
    Ok(())
}


