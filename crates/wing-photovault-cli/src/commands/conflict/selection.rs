use anyhow::Result;
use wing_photovault_core::config::Config;
use wing_photovault_core::model::{BackupMode, StorageTier};
use wing_photovault_db::{ConflictFileDetail, Database};

pub(super) fn is_prefix(path: &str) -> bool {
    path.ends_with(['/', '\\', '*'])
}

pub(super) fn normalize_prefix(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('*').to_string()
}

fn managed_non_backup_storage_ids(cfg: &Config) -> Vec<&str> {
    cfg.storages
        .iter()
        .filter(|s| {
            s.allows_mutation()
                && s.tier != StorageTier::Backup
                && s.tier != StorageTier::Quarantine
                && s.backup_mode == BackupMode::None
        })
        .map(|s| s.id.as_str())
        .collect()
}

pub(super) fn conflict_pairs(
    db: &Database,
    cfg: &Config,
    storage_filter: Option<&str>,
    path: Option<&str>,
    backup_filter: Option<&str>,
) -> Result<Vec<(ConflictFileDetail, ConflictFileDetail)>> {
    let prefix = path.map(normalize_prefix);
    if let (Some(src), Some(dst)) = (storage_filter, backup_filter) {
        return Ok(db.list_same_path_conflicts(src, dst, prefix.as_deref())?);
    }
    let managed_ids = match storage_filter {
        Some(id) => vec![id],
        None => managed_non_backup_storage_ids(cfg),
    };
    let mut pairs = db.list_all_managed_conflicts(&managed_ids, prefix.as_deref())?;
    if let Some(id) = backup_filter {
        pairs.retain(|(_, dst)| dst.storage_id == id);
    }
    Ok(pairs)
}
