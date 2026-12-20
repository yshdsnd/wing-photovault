use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Serialize;

use super::config::require_storage_key;
use super::probe::bump_storage_probe_epoch;
use super::validate_exact_identifier;
use crate::error::{DbError, DbResult};
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Row from `storage_mounts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageMountRow {
    pub storage_key: i64,
    pub storage_id: String,
    pub host_id: String,
    pub root_path: PathBuf,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Database {
    /// Upsert a host-specific mount path in `storage_mounts`.
    ///
    /// Changing `root_path` fires the `invalidate_path` trigger, deleting `mount_probe`
    /// for `(storage_key, host_id)` so the host returns to `Unobserved`.
    pub fn upsert_storage_mount(
        &self,
        storage_id: &str,
        host_id: &str,
        root_path: &Path,
    ) -> DbResult<i64> {
        let storage_id = validate_exact_identifier("storage id", storage_id)?;
        let host_id = validate_exact_identifier("host_id", host_id)?;
        let root_str = root_path.to_string_lossy();
        if root_str.trim().is_empty() {
            return Err(DbError::InvalidInput(
                "mount root_path must not be empty".into(),
            ));
        }
        let now = now_utc_ns()?;
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let key = require_storage_key(&tx, storage_id)?;
        let prev_root: Option<String> = tx
            .query_row(
                "SELECT root_path FROM storage_mounts WHERE storage_key = ?1 AND host_id = ?2",
                params![key, host_id],
                |r| r.get(0),
            )
            .optional()?;
        tx.execute(
            "INSERT INTO storage_mounts (storage_key, host_id, root_path, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(storage_key, host_id) DO UPDATE SET
               root_path = excluded.root_path,
               updated_at = excluded.updated_at",
            params![key, host_id, root_str.as_ref(), now],
        )?;
        if prev_root.as_deref() != Some(root_str.as_ref()) {
            bump_storage_probe_epoch(&tx)?;
        }
        tx.commit()?;
        Ok(key)
    }

    /// Resolve a mount strictly for `(storage_id, host_id)`.
    /// Never falls back to another host's mount or `legacy_location`.
    pub fn get_storage_mount(
        &self,
        storage_id: &str,
        host_id: &str,
    ) -> DbResult<Option<StorageMountRow>> {
        self.conn
            .query_row(
                "SELECT m.storage_key, c.id, m.host_id, m.root_path, m.created_at, m.updated_at
                 FROM storage_mounts m
                 JOIN storage_config c ON c.storage_key = m.storage_key
                 WHERE c.id = ?1 AND m.host_id = ?2",
                params![storage_id, host_id],
                |r| {
                    Ok(StorageMountRow {
                        storage_key: r.get(0)?,
                        storage_id: r.get(1)?,
                        host_id: r.get(2)?,
                        root_path: PathBuf::from(r.get::<_, String>(3)?),
                        created_at: r.get(4)?,
                        updated_at: r.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }
}
