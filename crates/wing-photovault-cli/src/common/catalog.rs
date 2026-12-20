//! Open the configured catalog without changing the command's access policy.
use anyhow::Result;
use wing_photovault_core::config::Config;
use wing_photovault_core::model::current_host_os;
use wing_photovault_db::Database;

pub(crate) fn read_only(cfg: &Config) -> Result<Database> {
    Ok(Database::open_read_only(&cfg.general.db_path)?.with_host(&cfg.host.id))
}

pub(crate) fn preview(cfg: &Config) -> Result<Database> {
    Ok(Database::open_preview(&cfg.general.db_path)?.with_host(&cfg.host.id))
}

pub(crate) fn open(cfg: &Config) -> Result<Database> {
    Ok(Database::open(&cfg.general.db_path)?.with_host(&cfg.host.id))
}

/// Commands such as conflict resolution must not implicitly register a host.
pub(crate) fn preview_or_open(cfg: &Config, dry_run: bool) -> Result<Database> {
    if dry_run {
        preview(cfg)
    } else {
        open(cfg)
    }
}

pub(crate) fn open_and_register_host(cfg: &Config) -> Result<Database> {
    let db = open(cfg)?;
    db.upsert_host(&cfg.host.id, &cfg.host.name, current_host_os())?;
    Ok(db)
}

/// Only for actions that register the host on execution.
pub(crate) fn preview_or_register_host(cfg: &Config, dry_run: bool) -> Result<Database> {
    if dry_run {
        preview(cfg)
    } else {
        open_and_register_host(cfg)
    }
}

#[cfg(test)]
mod tests;
