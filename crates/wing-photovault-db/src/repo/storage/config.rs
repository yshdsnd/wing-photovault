use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use wing_photovault_core::config::StorageConfig;

use super::identity::normalize_volume_id;
use super::probe::bump_storage_probe_epoch;
use super::validate_exact_identifier;
use crate::error::{DbError, DbResult};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Row from `storage_config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageConfigRow {
    pub storage_key: i64,
    pub id: String,
    pub media_type: String,
    pub tier: String,
    pub volume_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub access_mode: String,
    pub backup_mode: String,
    pub failure_domain: Option<String>,
    pub priority: i64,
    pub backup_domain: Option<String>,
    pub retired: bool,
}

/// Read-only historical row from `legacy_location`.
/// Never used as a mount path fallback or current host observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LegacyLocationRow {
    pub storage_key: i64,
    pub root_path: String,
    pub status: String,
    pub last_seen_at: Option<i64>,
}

// Keep the caller's connection (including any uncommitted transaction).
// Callers that expect SQLite's QueryReturnedNoRows use this directly.
pub(in crate::repo) fn lookup_storage_key(
    conn: &rusqlite::Connection,
    storage_id: &str,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT storage_key FROM storage_config WHERE id = ?1",
        params![storage_id],
        |r| r.get(0),
    )
}

pub(in crate::repo) fn require_storage_key(
    conn: &rusqlite::Connection,
    storage_id: &str,
) -> DbResult<i64> {
    lookup_storage_key(conn, storage_id)
        .optional()?
        .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))
}

fn normalize_non_empty(label: &str, raw: &str) -> DbResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DbError::InvalidInput(format!("{label} must not be empty")));
    }
    Ok(trimmed.to_string())
}

fn row_to_storage_config(r: &rusqlite::Row<'_>) -> rusqlite::Result<StorageConfigRow> {
    Ok(StorageConfigRow {
        storage_key: r.get(0)?,
        id: r.get(1)?,
        media_type: r.get(2)?,
        tier: r.get(3)?,
        volume_id: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        access_mode: r.get(7)?,
        backup_mode: r.get(8)?,
        failure_domain: r.get(9)?,
        priority: r.get(10)?,
        backup_domain: r.get(11)?,
        retired: r.get::<_, i64>(12)? != 0,
    })
}

impl Database {
    pub fn get_storage_volume_id(&self, id: &str) -> DbResult<Option<String>> {
        Ok(self.get_storage_config(id)?.and_then(|s| s.volume_id))
    }

    /// Insert or update a host record in `hosts` using UTC nanosecond timestamps.
    pub fn upsert_host(&self, host_id: &str, name: &str, os: &str) -> DbResult<()> {
        let host_id = validate_exact_identifier("host_id", host_id)?;
        let name = normalize_non_empty("host name", name)?;
        let os = normalize_non_empty("host os", os)?;
        let now = now_utc_ns()?;
        self.conn.execute(
            "INSERT INTO hosts (id, name, os, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               os = excluded.os,
               updated_at = excluded.updated_at",
            params![host_id, name, os, now],
        )?;
        Ok(())
    }

    /// Resolve a public storage name (`id`) to its internal integer `storage_key`.
    pub fn resolve_storage_key(&self, storage_id: &str) -> DbResult<Option<i64>> {
        lookup_storage_key(&self.conn, storage_id)
            .optional()
            .map_err(Into::into)
    }

    /// Resolve an internal integer `storage_key` back to its public storage name (`id`).
    pub fn resolve_storage_id(&self, storage_key: i64) -> DbResult<Option<String>> {
        self.conn
            .query_row(
                "SELECT id FROM storage_config WHERE storage_key = ?1",
                params![storage_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch `storage_config` by public `id`.
    pub fn get_storage_config(&self, storage_id: &str) -> DbResult<Option<StorageConfigRow>> {
        self.conn
            .query_row(
                "SELECT storage_key, id, media_type, tier, volume_id, created_at, updated_at,
                        access_mode, backup_mode, failure_domain, priority, backup_domain, retired
                 FROM storage_config WHERE id = ?1",
                params![storage_id],
                row_to_storage_config,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch `storage_config` by internal `storage_key`.
    pub fn get_storage_config_by_key(&self, storage_key: i64) -> DbResult<Option<StorageConfigRow>> {
        self.conn
            .query_row(
                "SELECT storage_key, id, media_type, tier, volume_id, created_at, updated_at,
                        access_mode, backup_mode, failure_domain, priority, backup_domain, retired
                 FROM storage_config WHERE storage_key = ?1",
                params![storage_key],
                row_to_storage_config,
            )
            .optional()
            .map_err(Into::into)
    }

    /// List all configured storages ordered by `storage_key ASC`.
    pub fn list_storage_configs(&self) -> DbResult<Vec<StorageConfigRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT storage_key, id, media_type, tier, volume_id, created_at, updated_at,
                    access_mode, backup_mode, failure_domain, priority, backup_domain, retired
             FROM storage_config ORDER BY storage_key ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_storage_config)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Fetch read-only historical location/online metadata from `legacy_location`, if any.
    pub fn get_legacy_location(&self, storage_key: i64) -> DbResult<Option<LegacyLocationRow>> {
        self.conn
            .query_row(
                "SELECT storage_key, root_path, status, last_seen_at
                 FROM legacy_location WHERE storage_key = ?1",
                params![storage_key],
                |r| {
                    Ok(LegacyLocationRow {
                        storage_key: r.get(0)?,
                        root_path: r.get(1)?,
                        status: r.get(2)?,
                        last_seen_at: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    /// Insert or update `storage_config` for `cfg`, returning its stable integer `storage_key`.
    ///
    /// - Preserves existing `storage_key` and never physically deletes or renames `id`.
    /// - Never clears an already-registered `volume_id` when `cfg.volume_id` is `None`.
    /// - Refuses to silently overwrite a DIFFERENT registered `volume_id` (Fail Closed;
    ///   use `reregister_storage_volume_id` explicitly).
    /// - Changing `retired` or setting initial `volume_id` fires the `invalidate_identity`
    ///   trigger, clearing stale `mount_probe` rows across all hosts.
    pub fn upsert_storage_config(&self, cfg: &StorageConfig, retired: bool) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", &cfg.id)?;
        let cfg_vid = cfg
            .volume_id
            .as_deref()
            .map(normalize_volume_id)
            .transpose()?;
        let now = now_utc_ns()?;
        let priority = cfg.effective_priority();
        let retired_int: i64 = i64::from(retired);

        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let existing: Option<(i64, Option<String>, i64)> = tx
            .query_row(
                "SELECT storage_key, volume_id, retired FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let storage_key = if let Some((key, existing_vid, existing_retired)) = existing {
            let effective_vid = match (existing_vid.clone(), cfg_vid) {
                (Some(old), Some(new)) if old != new => {
                    return Err(DbError::InvalidInput(format!(
                        "refusing to silently overwrite registered volume_id for storage '{}' (registered '{}', config '{}'); use explicit reregister_storage_volume_id",
                        storage_id, old, new
                    )));
                }
                (Some(old), _) => Some(old),
                (None, new) => new,
            };
            let identity_changed = effective_vid != existing_vid || retired_int != existing_retired;
            tx.execute(
                "UPDATE storage_config
                 SET media_type = ?1,
                     tier = ?2,
                     volume_id = ?3,
                     updated_at = ?4,
                     access_mode = ?5,
                     backup_mode = ?6,
                     failure_domain = COALESCE(?7, failure_domain),
                     priority = ?8,
                     backup_domain = ?9,
                     retired = ?10
                 WHERE storage_key = ?11",
                params![
                    cfg.media.as_str(),
                    cfg.tier.as_str(),
                    effective_vid,
                    now,
                    cfg.access_mode.as_str(),
                    cfg.backup_mode.as_str(),
                    cfg.failure_domain,
                    priority,
                    cfg.backup_domain,
                    retired_int,
                    key,
                ],
            )?;
            if identity_changed {
                bump_storage_probe_epoch(&tx)?;
            }
            key
        } else {
            tx.execute(
                "INSERT INTO storage_config (
                    id, media_type, tier, volume_id, created_at, updated_at,
                    access_mode, backup_mode, failure_domain, priority, backup_domain, retired
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    storage_id,
                    cfg.media.as_str(),
                    cfg.tier.as_str(),
                    cfg_vid,
                    now,
                    cfg.access_mode.as_str(),
                    cfg.backup_mode.as_str(),
                    cfg.failure_domain,
                    priority,
                    cfg.backup_domain,
                    retired_int,
                ],
            )?;
            tx.last_insert_rowid()
        };

        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(storage_key)
    }

    /// Explicitly retire or un-retire a storage (triggers `invalidate_identity` on change).
    pub fn set_storage_retired(&self, storage_id: &str, retired: bool) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (key, prev_retired): (i64, i64) = tx
            .query_row(
                "SELECT storage_key, retired FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| DbError::InvalidInput(format!("unknown storage '{storage_id}'")))?;
        let next_retired = i64::from(retired);
        tx.execute(
            "UPDATE storage_config SET retired = ?1, updated_at = ?2 WHERE storage_key = ?3",
            params![next_retired, now, key],
        )?;
        if next_retired != prev_retired {
            bump_storage_probe_epoch(&tx)?;
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(key)
    }
}
