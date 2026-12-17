use crate::cli::*;
use crate::common::*;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use tracing::info;
use wing_photovault_core::model::{current_host_os, StorageStatus};
use wing_photovault_db::Database;

pub(crate) fn cmd_init(config_path: &Path, write_config: bool, format: OutputFormat) -> Result<()> {
    if write_config && !config_path.exists() {
        let example = include_str!("../../../../config.example.toml");
        std::fs::write(config_path, example)
            .with_context(|| format!("failed to write {}", config_path.display()))?;
        info!(path = %config_path.display(), "wrote starter config");
    }

    let cfg = load_config_or_default(config_path)?;
    let db = if cfg.general.db_path.exists() {
        Database::open(&cfg.general.db_path)
    } else {
        Database::create_new(&cfg.general.db_path)
    }
    .with_context(|| format!("failed to open DB: {}", cfg.general.db_path.display()))?;

    db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;

    for s in &cfg.storages {
        let status = if s.root.exists() {
            StorageStatus::Online
        } else {
            StorageStatus::Offline
        };
        db.upsert_storage(s, &cfg.host.id, status)?;
    }

    #[derive(Serialize)]
    struct InitResult {
        db_path: String,
        storages_registered: usize,
    }

    let res = InitResult {
        db_path: cfg.general.db_path.to_string_lossy().into_owned(),
        storages_registered: cfg.storages.len(),
    };

    match format {
        OutputFormat::Json | OutputFormat::Jsonl => {
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        OutputFormat::Text => {
            println!("Initialized database: {}", res.db_path);
            println!("Registered storages: {}", res.storages_registered);
        }
    }
    Ok(())
}
