use rusqlite::{params, OptionalExtension, Transaction};
use wing_photovault_core::model::HashAlgorithm;

use super::guards::verify_content_matches_history_in_tx;
use super::types::{
    ActiveRetentionRow, RetentionHistoryRow, RetentionKind, RetentionObservation, RetentionOutcome,
};
use crate::error::{DbError, DbResult};
use crate::repo::file_ops::parse_hash_algo;
use crate::repo::journal::record_commit_error_preserving_verified_pending;
use crate::repo::storage::validate_safe_rel_path;
use crate::Database;

fn next_retention_legacy_id_in_tx(tx: &Transaction<'_>, kind: RetentionKind) -> DbResult<i64> {
    let meta_key = kind.seq_meta_key();
    let meta_raw: Option<String> = tx
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = ?1",
            params![meta_key],
            |r| r.get(0),
        )
        .optional()?;
    let meta_seq = match meta_raw {
        Some(raw) => raw.trim().parse::<i64>().map_err(|_| {
            DbError::UnsupportedSchema(format!(
                "corrupt catalog_meta '{meta_key}' value '{raw}': expected non-negative integer"
            ))
        })?,
        None => 0,
    };
    if meta_seq < 0 {
        return Err(DbError::UnsupportedSchema(format!(
            "corrupt catalog_meta '{meta_key}' value {meta_seq}: must be >= 0"
        )));
    }
    let max_existing: i64 = tx.query_row(
        "SELECT COALESCE(MAX(legacy_id), 0) FROM retention_history WHERE kind = ?1",
        params![kind.as_str()],
        |r| r.get(0),
    )?;
    let next_id = meta_seq
        .max(max_existing)
        .checked_add(1)
        .ok_or_else(|| DbError::UnsupportedSchema(format!("{meta_key} sequence overflow")))?;
    tx.execute(
        "INSERT INTO catalog_meta (key, value, updated_at)
         VALUES (?1, ?2, datetime('now'))
         ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at",
        params![meta_key, next_id.to_string()],
    )?;
    Ok(next_id)
}

pub(super) fn resolve_current_asset_for_content(
    conn: &rusqlite::Connection,
    content_id: i64,
) -> DbResult<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT asset_id FROM asset_contents WHERE content_id = ?1",
            params![content_id],
            |r| r.get(0),
        )
        .optional()?)
}

pub(super) fn encode_d9_recovery_meta(payload: &serde_json::Value) -> String {
    format!("d9_recovery={payload}")
}

pub(super) fn record_d9_commit_error_preserving_verified_pending(
    conn: &rusqlite::Connection,
    journal_id: i64,
    actual_hash: Option<&str>,
    error_message: &str,
) {
    let existing: Option<String> = conn
        .query_row(
            "SELECT error_message FROM journal_history WHERE id = ?1",
            params![journal_id],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    let combined = match existing.filter(|s| !s.is_empty()) {
        Some(prev) => format!("{prev} | commit_error: {error_message}"),
        None => format!("commit_error: {error_message}"),
    };
    record_commit_error_preserving_verified_pending(conn, journal_id, actual_hash, &combined);
}

/// Insert `retention_history` (with atomic `legacy_id` allocation) and its matching single
/// `retained` row (`observation = 'unknown'`) inside an existing write transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_retention_and_entity_in_tx(
    tx: &Transaction<'_>,
    kind: RetentionKind,
    source_file: Option<i64>,
    source_asset: Option<i64>,
    content_id: i64,
    storage_key: i64,
    storage_id: &str,
    original_path: &str,
    original_role: &str,
    held_path: &str,
    hash_algo: HashAlgorithm,
    hash_hex: &str,
    bytes: u64,
    reason: &str,
    last_copy: Option<bool>,
    entered: i64,
    expires: Option<i64>,
    restore_role: &str,
) -> DbResult<(i64, i64)> {
    validate_safe_rel_path(original_path)?;
    // Explicit external CLI quarantine destinations
    // retain their absolute location. Mount-relative APIs reject these on use.
    if !std::path::Path::new(held_path).is_absolute() {
        validate_safe_rel_path(held_path)?;
    }
    verify_content_matches_history_in_tx(tx, content_id, hash_algo, hash_hex, bytes)?;

    // Reject duplicate active retained path on the same storage before inserting history.
    let dup_exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM retained WHERE storage_key = ?1 AND held_path = ?2)",
        params![storage_key, held_path],
        |r| r.get(0),
    )?;
    if dup_exists {
        return Err(DbError::InvalidInput(format!(
            "refusing retention: active retained entity already exists at '{storage_id}:{held_path}'"
        )));
    }

    let legacy_id = next_retention_legacy_id_in_tx(tx, kind)?;
    let last_copy_int = last_copy.map(|b| if b { 1i64 } else { 0i64 });
    tx.execute(
        "INSERT INTO retention_history (
            kind, legacy_id, source_file, source_asset, source_content,
            storage, original_path, original_role, held_path,
            hash_algo, hash_hex, bytes, reason, last_copy,
            entered, expires, restored, deleted, outcome
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9,
            ?10, ?11, ?12, ?13, ?14,
            ?15, ?16, NULL, NULL, NULL
         )",
        params![
            kind.as_str(),
            legacy_id,
            source_file,
            source_asset,
            content_id,
            storage_id,
            original_path,
            original_role,
            held_path,
            hash_algo.as_str(),
            hash_hex,
            bytes as i64,
            reason,
            last_copy_int,
            entered,
            expires,
        ],
    )?;
    let event_id = tx.last_insert_rowid();

    // Always bind `retained.asset_id` to CURRENT `asset_contents` ownership (not historical source_asset).
    let current_asset_id = resolve_current_asset_for_content(tx, content_id)?;
    tx.execute(
        "INSERT INTO retained (
            event_id, storage_key, held_path, asset_id, content_id, restore_role, observation
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'unknown')",
        params![
            event_id,
            storage_key,
            held_path,
            current_asset_id,
            content_id,
            restore_role,
        ],
    )?;

    Ok((event_id, legacy_id))
}

/// Close an active retention event inside an existing write transaction:
/// updates ONLY `outcome` (+ `restored` or `deleted` timestamp) on `retention_history` while
/// keeping all snapshot columns immutable, and removes EXACTLY 1 matching row from `retained`.
pub(crate) fn close_retention_event_in_tx(
    tx: &Transaction<'_>,
    event_id: i64,
    outcome: RetentionOutcome,
    now_ns: i64,
) -> DbResult<()> {
    let (restored_ts, deleted_ts) = match outcome {
        RetentionOutcome::Restored => (Some(now_ns), None),
        RetentionOutcome::Deleted => (None, Some(now_ns)),
        RetentionOutcome::Trashed | RetentionOutcome::Quarantined => (None, None),
    };
    let hist_updated = tx.execute(
        "UPDATE retention_history
         SET outcome = ?1,
             restored = COALESCE(?2, restored),
             deleted = COALESCE(?3, deleted)
         WHERE event_id = ?4 AND outcome IS NULL",
        params![outcome.as_str(), restored_ts, deleted_ts, event_id],
    )?;
    if hist_updated != 1 {
        return Err(DbError::InvalidInput(format!(
            "refusing to close retention event #{event_id}: event is missing or already closed"
        )));
    }
    let retained_deleted = tx.execute(
        "DELETE FROM retained WHERE event_id = ?1",
        params![event_id],
    )?;
    if retained_deleted != 1 {
        return Err(DbError::UnsupportedSchema(format!(
            "inconsistent retention state: closing active event #{event_id} deleted {retained_deleted} retained row(s) (expected 1)"
        )));
    }
    Ok(())
}

fn row_to_history(r: &rusqlite::Row<'_>) -> rusqlite::Result<RetentionHistoryRow> {
    let kind_raw: String = r.get(1)?;
    let algo_raw: String = r.get(10)?;
    let last_copy_raw: Option<i64> = r.get(14)?;
    let outcome_raw: Option<String> = r.get(19)?;
    Ok(RetentionHistoryRow {
        event_id: r.get(0)?,
        kind: RetentionKind::parse_str(&kind_raw).unwrap_or(RetentionKind::Trash),
        legacy_id: r.get(2)?,
        source_file: r.get(3)?,
        source_asset: r.get(4)?,
        source_content: r.get(5)?,
        storage: r.get(6)?,
        original_path: r.get(7)?,
        original_role: r.get(8)?,
        held_path: r.get(9)?,
        hash_algo: parse_hash_algo(&algo_raw),
        hash_hex: r.get(11)?,
        bytes: r.get::<_, i64>(12)?.max(0) as u64,
        reason: r.get(13)?,
        last_copy: last_copy_raw.map(|v| v != 0),
        entered: r.get(15)?,
        expires: r.get(16)?,
        restored: r.get(17)?,
        deleted: r.get(18)?,
        outcome: outcome_raw.as_deref().and_then(RetentionOutcome::parse_str),
    })
}

fn row_to_active(r: &rusqlite::Row<'_>) -> rusqlite::Result<ActiveRetentionRow> {
    let kind_raw: String = r.get(1)?;
    let obs_raw: String = r.get(9)?;
    let algo_raw: String = r.get(13)?;
    Ok(ActiveRetentionRow {
        event_id: r.get(0)?,
        kind: RetentionKind::parse_str(&kind_raw).unwrap_or(RetentionKind::Trash),
        legacy_id: r.get(2)?,
        storage_key: r.get(3)?,
        storage_id: r.get(4)?,
        held_path: r.get(5)?,
        asset_id: r.get(6)?,
        content_id: r.get(7)?,
        restore_role: r.get(8)?,
        observation: RetentionObservation::parse_str(&obs_raw)
            .unwrap_or(RetentionObservation::Unknown),
        original_storage: r.get(10)?,
        original_path: r.get(11)?,
        source_file: r.get(12)?,
        hash_algo: parse_hash_algo(&algo_raw),
        hash_hex: r.get(14)?,
        bytes: r.get::<_, i64>(15)?.max(0) as u64,
    })
}

impl Database {
    /// Fetch a `retention_history` row by `event_id`.
    pub fn get_retention_history(&self, event_id: i64) -> DbResult<Option<RetentionHistoryRow>> {
        self.conn
            .query_row(
                "SELECT event_id, kind, legacy_id, source_file, source_asset, source_content,
                        storage, original_path, original_role, held_path, hash_algo, hash_hex,
                        bytes, reason, last_copy, entered, expires, restored, deleted, outcome
                 FROM retention_history
                 WHERE event_id = ?1",
                params![event_id],
                row_to_history,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch a `retention_history` row by `(kind, legacy_id)`.
    pub fn get_retention_history_by_legacy_id(
        &self,
        kind: RetentionKind,
        legacy_id: i64,
    ) -> DbResult<Option<RetentionHistoryRow>> {
        self.conn
            .query_row(
                "SELECT event_id, kind, legacy_id, source_file, source_asset, source_content,
                        storage, original_path, original_role, held_path, hash_algo, hash_hex,
                        bytes, reason, last_copy, entered, expires, restored, deleted, outcome
                 FROM retention_history
                 WHERE kind = ?1 AND legacy_id = ?2",
                params![kind.as_str(), legacy_id],
                row_to_history,
            )
            .optional()
            .map_err(Into::into)
    }

    /// Fetch an active `retained` entity joined with its `retention_history` row.
    pub fn get_active_retention(&self, event_id: i64) -> DbResult<Option<ActiveRetentionRow>> {
        self.conn
            .query_row(
                "SELECT r.event_id, h.kind, h.legacy_id, r.storage_key, s.id, r.held_path,
                        r.asset_id, r.content_id, r.restore_role, r.observation,
                        h.storage, h.original_path, h.source_file, h.hash_algo, h.hash_hex, h.bytes
                 FROM retained r
                 JOIN retention_history h ON h.event_id = r.event_id
                 JOIN storage_config s ON s.storage_key = r.storage_key
                 WHERE r.event_id = ?1 AND h.outcome IS NULL",
                params![event_id],
                row_to_active,
            )
            .optional()
            .map_err(Into::into)
    }

    /// List active `retained` entities, optionally filtered by `kind`.
    pub fn list_active_retentions(
        &self,
        kind: Option<RetentionKind>,
    ) -> DbResult<Vec<ActiveRetentionRow>> {
        let mut sql = String::from(
            "SELECT r.event_id, h.kind, h.legacy_id, r.storage_key, s.id, r.held_path,
                    r.asset_id, r.content_id, r.restore_role, r.observation,
                    h.storage, h.original_path, h.source_file, h.hash_algo, h.hash_hex, h.bytes
             FROM retained r
             JOIN retention_history h ON h.event_id = r.event_id
             JOIN storage_config s ON s.storage_key = r.storage_key
             WHERE h.outcome IS NULL",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(k) = kind {
            sql.push_str(" AND h.kind = ?");
            binds.push(k.as_str().to_string().into());
        }
        sql.push_str(" ORDER BY h.entered DESC, r.event_id DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), row_to_active)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}
