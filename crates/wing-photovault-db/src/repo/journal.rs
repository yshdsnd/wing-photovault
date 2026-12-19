//! D10a: Catalog operation history (`journal_history`), live pending references
//! (`journal_pending`), and partial-index (`journal_open`) consistency verification.
//!
//! Design contract: `docs/development/schema-v11.md` §D10a/b, `docs/development/benchmarks/b9-journal.md`,
//! and `crates/wing-photovault-db/src/schema.sql`.

use std::collections::BTreeSet;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;

use crate::error::{DbError, DbResult};
use crate::model::{JournalEntryInput, JournalFilter, JournalRow, JournalState};
use crate::repo::time::{format_utc_ns, now_utc_ns};
use crate::Database;

/// Live pending reference row in `journal_pending`.
///
/// Created ONLY for open states (`planned`, `copied`, `verified`) with the exact same `id`
/// as `journal_history`, holding live foreign keys (`host_id`, `asset_id`, `file_id`, `src_key`,
/// `dst_key`) so referenced rows cannot be deleted while an operation is in progress.
/// Removed atomically on any terminal state transition (`committed`, `failed`, `rolled_back`,
/// `resolved`, `ignored`) while preserving the full historical snapshot in `journal_history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalPendingRow {
    pub id: i64,
    pub host_id: Option<String>,
    pub asset_id: Option<i64>,
    pub file_id: Option<i64>,
    pub src_key: Option<i64>,
    pub dst_key: Option<i64>,
}

/// Result of bidirectionally comparing the `journal_open` partial index ID set
/// (`journal_history WHERE state IN ('planned','copied','verified')`) against `journal_pending`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JournalConsistencyReport {
    pub open_history_ids: Vec<i64>,
    pub pending_ids: Vec<i64>,
    pub only_in_history: Vec<i64>,
    pub only_in_pending: Vec<i64>,
}

impl JournalConsistencyReport {
    pub fn is_consistent(&self) -> bool {
        self.only_in_history.is_empty() && self.only_in_pending.is_empty()
    }
}

fn resolve_required_storage_key(
    tx: &Transaction<'_>,
    role: &str,
    storage_id: Option<&str>,
) -> DbResult<Option<i64>> {
    let Some(raw) = storage_id else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw {
        return Err(DbError::InvalidInput(format!(
            "invalid {role} '{raw}': must be non-empty without surrounding whitespace"
        )));
    }
    let key: Option<i64> = tx
        .query_row(
            "SELECT storage_key FROM storage_config WHERE id = ?1",
            params![raw],
            |r| r.get(0),
        )
        .optional()?;
    match key {
        Some(k) => Ok(Some(k)),
        None => Err(DbError::InvalidInput(format!(
            "unknown {role} '{raw}' in storage_config for pending journal operation"
        ))),
    }
}

fn validate_state_transition(id: i64, current: JournalState, next: JournalState) -> DbResult<()> {
    use JournalState::*;
    let allowed = match current {
        Planned => matches!(
            next,
            Copied | Verified | Committed | Failed | RolledBack | Resolved | Ignored
        ),
        Copied => matches!(
            next,
            Verified | Committed | Failed | RolledBack | Resolved | Ignored
        ),
        Verified => matches!(
            next,
            Committed | Failed | RolledBack | Resolved | Ignored
        ),
        // `failed` remains in history for separate review; retries MUST use a new journal ID.
        Failed => matches!(next, Resolved | Ignored),
        // Terminal states cannot be reopened or re-committed (prevents double-resume).
        Committed | RolledBack | Resolved | Ignored => false,
    };
    if !allowed {
        return Err(DbError::InvalidInput(format!(
            "invalid journal state transition for entry #{id}: '{}' -> '{}'",
            current.as_str(),
            next.as_str()
        )));
    }
    Ok(())
}

pub(super) fn insert_entry_in_tx(
    tx: &Transaction<'_>,
    input: &JournalEntryInput,
    now_ns: i64,
) -> DbResult<i64> {
    if input.op_group_id.trim().is_empty() {
        return Err(DbError::InvalidInput(
            "journal op_group_id must be non-empty".into(),
        ));
    }

    tx.execute(
        "INSERT INTO journal_history (
            op_group_id, op_type, state, host_id, asset_id, file_id,
            src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
            expected_algo, expected_hash, actual_hash, byte_size, error_message,
            created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16)",
        params![
            input.op_group_id,
            input.op_type.as_str(),
            input.state.as_str(),
            input.host_id,
            input.asset_id,
            input.file_id,
            input.src_storage_id,
            input.src_rel_path,
            input.dst_storage_id,
            input.dst_rel_path,
            input.expected_algo,
            input.expected_hash,
            input.actual_hash,
            input.byte_size,
            input.error_message,
            now_ns,
        ],
    )?;
    let id = tx.last_insert_rowid();

    if !input.state.is_terminal() {
        let src_key =
            resolve_required_storage_key(tx, "src_storage_id", input.src_storage_id.as_deref())?;
        let dst_key =
            resolve_required_storage_key(tx, "dst_storage_id", input.dst_storage_id.as_deref())?;
        tx.execute(
            "INSERT INTO journal_pending (id, host_id, asset_id, file_id, src_key, dst_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                input.host_id,
                input.asset_id,
                input.file_id,
                src_key,
                dst_key,
            ],
        )?;
    } else if input.state == JournalState::Committed {
        resolve_prior_failed_for_dst(
            tx,
            now_ns,
            input.op_type.as_str(),
            input.dst_storage_id.as_deref(),
            input.dst_rel_path.as_deref(),
            input.expected_algo.as_deref(),
            input.expected_hash.as_deref(),
            input.actual_hash.as_deref(),
        )?;
    }

    Ok(id)
}

#[allow(clippy::too_many_arguments)]
fn resolve_prior_failed_for_dst(
    tx: &Transaction<'_>,
    now_ns: i64,
    op_type: &str,
    dst_storage_id: Option<&str>,
    dst_rel_path: Option<&str>,
    expected_algo: Option<&str>,
    expected_hash: Option<&str>,
    actual_hash: Option<&str>,
) -> DbResult<()> {
    let (Some(dst_st), Some(dst_rel), Some(algo), Some(hash)) = (
        dst_storage_id.filter(|s| !s.is_empty()),
        dst_rel_path.filter(|s| !s.is_empty()),
        expected_algo.filter(|s| !s.is_empty()),
        expected_hash.filter(|s| !s.is_empty()),
    ) else {
        // Cannot verify same-content success without full destination + hash identity;
        // leave prior failed rows untouched for explicit review.
        return Ok(());
    };
    if let Some(actual) = actual_hash.filter(|s| !s.is_empty()) {
        if actual != hash {
            return Ok(());
        }
    }
    tx.execute(
        "UPDATE journal_history
         SET state = 'resolved',
             error_message = CASE
                 WHEN error_message IS NULL OR error_message = '' THEN 'resolved by subsequent committed copy'
                 ELSE error_message || ' | resolved by subsequent committed copy'
             END,
             updated_at = ?1
         WHERE state = 'failed'
           AND op_type = ?2
           AND dst_storage_id = ?3
           AND dst_rel_path = ?4
           AND expected_algo = ?5
           AND expected_hash = ?6",
        params![now_ns, op_type, dst_st, dst_rel, algo, hash],
    )?;
    Ok(())
}

fn row_to_journal(r: &rusqlite::Row<'_>) -> rusqlite::Result<JournalRow> {
    let created_ns: i64 = r.get(16)?;
    let updated_ns: i64 = r.get(17)?;
    Ok(JournalRow {
        id: r.get(0)?,
        op_group_id: r.get(1)?,
        op_type: r.get(2)?,
        state: r.get(3)?,
        host_id: r.get(4)?,
        asset_id: r.get(5)?,
        file_id: r.get(6)?,
        src_storage_id: r.get(7)?,
        src_rel_path: r.get(8)?,
        dst_storage_id: r.get(9)?,
        dst_rel_path: r.get(10)?,
        expected_algo: r.get(11)?,
        expected_hash: r.get(12)?,
        actual_hash: r.get(13)?,
        byte_size: r.get(14)?,
        error_message: r.get(15)?,
        created_at: format_utc_ns(created_ns),
        updated_at: format_utc_ns(updated_ns),
    })
}

/// Verify inside an active write transaction that journal entry `id` is still in `'verified'`
/// state and still owns its live `journal_pending` row (matching `expected_file_id` when given).
pub(crate) fn ensure_journal_verified_pending_in_tx(
    tx: &Transaction<'_>,
    id: i64,
    expected_file_id: Option<i64>,
) -> DbResult<()> {
    let state_opt: Option<String> = tx
        .query_row(
            "SELECT state FROM journal_history WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(state_str) = state_opt else {
        return Err(DbError::InvalidInput(format!(
            "refusing journal commit/removal: unknown journal entry #{id}"
        )));
    };
    if state_str != JournalState::Verified.as_str() {
        return Err(DbError::InvalidInput(format!(
            "refusing journal commit/removal: entry #{id} is in state '{state_str}', expected 'verified'"
        )));
    }
    let pending_row: Option<Option<i64>> = tx
        .query_row(
            "SELECT file_id FROM journal_pending WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(pending_file_id) = pending_row else {
        return Err(DbError::InvalidInput(format!(
            "refusing journal commit/removal: entry #{id} no longer owns a journal_pending row"
        )));
    };
    if let Some(exp_fid) = expected_file_id {
        if pending_file_id != Some(exp_fid) {
            return Err(DbError::InvalidInput(format!(
                "refusing journal commit/removal: entry #{id} journal_pending.file_id is {pending_file_id:?}, expected Some({exp_fid})"
            )));
        }
    }
    Ok(())
}

/// Apply a D10a state transition to `journal_history` and `journal_pending` inside an existing
/// write transaction, enforcing monotonic transitions, exact affected-row counts, pending
/// reference invariants, and same-content auto-resolution of prior `failed` rows on `Committed`.
pub(crate) fn transition_journal_state_in_tx(
    tx: &Transaction<'_>,
    id: i64,
    next_state: JournalState,
    actual_hash: Option<&str>,
    error_message: Option<&str>,
    now_ns: i64,
) -> DbResult<()> {
    struct TransitionRow {
        state: String,
        op_type: String,
        dst_storage_id: Option<String>,
        dst_rel_path: Option<String>,
        expected_algo: Option<String>,
        expected_hash: Option<String>,
        actual_hash: Option<String>,
    }
    let current_row: Option<TransitionRow> = tx
        .query_row(
            "SELECT state, op_type, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash
             FROM journal_history WHERE id = ?1",
            params![id],
            |r| {
                Ok(TransitionRow {
                    state: r.get(0)?,
                    op_type: r.get(1)?,
                    dst_storage_id: r.get(2)?,
                    dst_rel_path: r.get(3)?,
                    expected_algo: r.get(4)?,
                    expected_hash: r.get(5)?,
                    actual_hash: r.get(6)?,
                })
            },
        )
        .optional()?;
    let Some(TransitionRow {
        state: cur_state_str,
        op_type,
        dst_storage_id,
        dst_rel_path,
        expected_algo,
        expected_hash,
        actual_hash: existing_actual_hash,
    }) = current_row
    else {
        return Err(DbError::InvalidInput(format!(
            "unknown journal entry #{id}"
        )));
    };
    let cur_state = JournalState::parse_str(&cur_state_str).ok_or_else(|| {
        DbError::UnsupportedSchema(format!(
            "unrecognized journal_history.state '{cur_state_str}' on entry #{id}"
        ))
    })?;
    validate_state_transition(id, cur_state, next_state)?;

    let updated = tx.execute(
        "UPDATE journal_history
         SET state = ?1,
             actual_hash = COALESCE(?2, actual_hash),
             error_message = COALESCE(?3, error_message),
             updated_at = ?4
         WHERE id = ?5 AND state = ?6",
        params![
            next_state.as_str(),
            actual_hash,
            error_message,
            now_ns,
            id,
            cur_state.as_str()
        ],
    )?;
    if updated != 1 {
        return Err(DbError::UnsupportedSchema(format!(
            "inconsistent journal update: expected 1 row updated for entry #{id} ('{}' -> '{}'), got {updated}",
            cur_state.as_str(),
            next_state.as_str()
        )));
    }

    if next_state.is_terminal() {
        if !cur_state.is_terminal() {
            // Transitioning from an open state MUST delete exactly 1 journal_pending row;
            // 0 deleted rows indicates a missing pending reference -> abort & roll back.
            let deleted =
                tx.execute("DELETE FROM journal_pending WHERE id = ?1", params![id])?;
            if deleted != 1 {
                return Err(DbError::UnsupportedSchema(format!(
                    "inconsistent journal state: open entry #{id} ('{}') was missing its journal_pending row on terminal transition to '{}'",
                    cur_state.as_str(),
                    next_state.as_str()
                )));
            }
        } else {
            // Terminal-to-terminal review transition (e.g. failed -> resolved/ignored)
            // expects no pending row.
            let stray_pending: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM journal_pending WHERE id = ?1)",
                params![id],
                |r| r.get(0),
            )?;
            if stray_pending {
                return Err(DbError::UnsupportedSchema(format!(
                    "inconsistent journal state: terminal entry #{id} ('{}') unexpectedly has a journal_pending row",
                    cur_state.as_str()
                )));
            }
        }
        if next_state == JournalState::Committed {
            let effective_actual = actual_hash.or(existing_actual_hash.as_deref());
            resolve_prior_failed_for_dst(
                tx,
                now_ns,
                &op_type,
                dst_storage_id.as_deref(),
                dst_rel_path.as_deref(),
                expected_algo.as_deref(),
                expected_hash.as_deref(),
                effective_actual,
            )?;
        }
    } else {
        let pending_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM journal_pending WHERE id = ?1)",
            params![id],
            |r| r.get(0),
        )?;
        if !pending_exists {
            return Err(DbError::UnsupportedSchema(format!(
                "inconsistent journal state: open entry #{id} is missing its journal_pending row"
            )));
        }
    }

    Ok(())
}

impl Database {
    pub fn batch_update_journal_states(
        &mut self,
        updates: &[(i64, JournalState, Option<&str>, Option<&str>)],
    ) -> DbResult<usize> {
        let tx = self.conn.transaction()?;
        let now = now_utc_ns()?;
        for &(id, state, hash, error) in updates {
            transition_journal_state_in_tx(&tx, id, state, hash, error, now)?;
        }
        tx.commit()?;
        Ok(updates.len())
    }
}

impl Database {
    /// Insert a new journal entry into `journal_history` and, if its initial state is open
    /// (`planned`, `copied`, `verified`), atomically insert the matching live FK row into
    /// `journal_pending` with the same `id` and resolved `storage_key`s.
    pub fn insert_journal_entry(&self, input: &JournalEntryInput) -> DbResult<i64> {
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let id = insert_entry_in_tx(&tx, input, now)?;
        tx.commit()?;
        Ok(id)
    }

    /// Insert a batch of journal entries atomically in a single transaction.
    pub fn insert_journal_entries_batch(&self, inputs: &[JournalEntryInput]) -> DbResult<Vec<i64>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut ids = Vec::with_capacity(inputs.len());
        for input in inputs {
            ids.push(insert_entry_in_tx(&tx, input, now)?);
        }
        tx.commit()?;
        Ok(ids)
    }

    /// Transition an existing journal entry to `next_state` atomically.
    ///
    /// - Enforces monotonic open progression (`planned` -> `copied` -> `verified` -> terminal).
    /// - Rejects reopening any terminal state (prevents double-resume); `failed` may only
    ///   transition to `resolved` or `ignored` (retries must create a new journal entry ID).
    /// - Deletes the matching `journal_pending` row on any terminal transition while keeping
    ///   the full snapshot in `journal_history`.
    pub fn update_journal_state(
        &self,
        id: i64,
        next_state: JournalState,
        actual_hash: Option<&str>,
        error_message: Option<&str>,
    ) -> DbResult<()> {
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        transition_journal_state_in_tx(&tx, id, next_state, actual_hash, error_message, now)?;
        tx.commit()?;
        Ok(())
    }

    /// Fetch a single entry from `journal_history` by `id`.
    pub fn get_journal_entry(&self, id: i64) -> DbResult<Option<JournalRow>> {
        self.conn
            .query_row(
                "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                        src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                        expected_algo, expected_hash, actual_hash, byte_size, error_message,
                        created_at, updated_at
                 FROM journal_history
                 WHERE id = ?1",
                params![id],
                row_to_journal,
            )
            .optional()
            .map_err(Into::into)
    }

    /// List journal entries ordered by `id DESC`.
    ///
    /// When `filter.incomplete_only` is `true`, uses the `journal_open` partial index
    /// (`state IN ('planned', 'copied', 'verified')`).
    pub fn list_journal_entries(&self, filter: &JournalFilter) -> DbResult<Vec<JournalRow>> {
        let mut sql = String::from(
            "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message,
                    created_at, updated_at
             FROM journal_history
             WHERE 1 = 1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(op) = &filter.op_type {
            sql.push_str(" AND LOWER(op_type) = LOWER(?)");
            binds.push(op.clone().into());
        }
        if let Some(st) = &filter.state {
            sql.push_str(" AND LOWER(state) = LOWER(?)");
            binds.push(st.clone().into());
        }
        if filter.incomplete_only {
            sql.push_str(" AND state IN ('planned', 'copied', 'verified')");
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(limit) = filter.limit {
            if limit > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((limit as i64).into());
            }
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), row_to_journal)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// List live `journal_pending` rows ordered by `id DESC`.
    pub fn list_pending_journal(&self, limit: Option<usize>) -> DbResult<Vec<JournalPendingRow>> {
        let mut sql = String::from(
            "SELECT id, host_id, asset_id, file_id, src_key, dst_key
             FROM journal_pending
             ORDER BY id DESC",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(lim) = limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                Ok(JournalPendingRow {
                    id: r.get(0)?,
                    host_id: r.get(1)?,
                    asset_id: r.get(2)?,
                    file_id: r.get(3)?,
                    src_key: r.get(4)?,
                    dst_key: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Count live pending operations in `journal_pending`.
    pub fn count_pending_journal(&self) -> DbResult<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM journal_pending", [], |r| r.get(0))
            .map_err(Into::into)
    }

    /// List IDs of `failed` entries in `journal_history` for `op_group_id` (`id ASC`).
    pub fn list_failed_journal_ids_by_group(&self, op_group_id: &str) -> DbResult<Vec<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM journal_history
             WHERE state = 'failed' AND op_group_id = ?1
             ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![op_group_id], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Bidirectionally compare the ID set in `journal_open` (`journal_history WHERE state IN
    /// ('planned','copied','verified')`) against `journal_pending` within a single read snapshot.
    pub fn verify_journal_pending_consistency(&self) -> DbResult<JournalConsistencyReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let mut open_stmt = tx.prepare(
            "SELECT id FROM journal_history
             WHERE state IN ('planned', 'copied', 'verified')
             ORDER BY id DESC",
        )?;
        let open_history_ids: Vec<i64> = open_stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut pend_stmt = tx.prepare("SELECT id FROM journal_pending ORDER BY id DESC")?;
        let pending_ids: Vec<i64> = pend_stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let open_set: BTreeSet<i64> = open_history_ids.iter().copied().collect();
        let pend_set: BTreeSet<i64> = pending_ids.iter().copied().collect();
        let only_in_history: Vec<i64> = open_set.difference(&pend_set).copied().collect();
        let only_in_pending: Vec<i64> = pend_set.difference(&open_set).copied().collect();

        Ok(JournalConsistencyReport {
            open_history_ids,
            pending_ids,
            only_in_history,
            only_in_pending,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::JournalOpType;
    use crate::repo::assets::CreateAssetInput;

    fn seed_host(db: &Database, id: &str) {
        db.conn()
            .execute(
                "INSERT INTO hosts (id, name, os, created_at, updated_at)
                 VALUES (?1, 'Workstation', 'windows', 1000, 1000)",
                params![id],
            )
            .unwrap();
    }

    fn seed_storage(db: &Database, id: &str, tier: &str) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO storage_config (id, media_type, tier, created_at, updated_at, retired)
                 VALUES (?1, 'ssd', ?2, 1000, 1000, 0)",
                params![id, tier],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    fn seed_file(db: &Database, sk: i64, hash_hex: &str, rel_path: &str, asset_id: i64) -> i64 {
        db.conn()
            .execute(
                "INSERT INTO contents (hash_algo, hash_hex, byte_size, media_kind, format, created_at)
                 VALUES ('blake3', ?1, 2048, 'image', 'jpg', 1000)",
                params![hash_hex],
            )
            .unwrap();
        let cid = db.conn().last_insert_rowid();
        db.assign_content_to_asset(cid, asset_id).unwrap();
        db.conn()
            .execute(
                "INSERT INTO files (
                    storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns,
                    content_id, asset_id, role, presence, created_at, updated_at
                 ) VALUES (?1, ?2, 'img.jpg', 'img', '.jpg', 2048, 1000, ?3, ?4, 'original', 'present', 1000, 1000)",
                params![sk, rel_path, cid, asset_id],
            )
            .unwrap();
        db.conn().last_insert_rowid()
    }

    #[allow(clippy::too_many_arguments)]
    fn sample_input(
        group: &str,
        state: JournalState,
        host_id: Option<&str>,
        asset_id: Option<i64>,
        file_id: Option<i64>,
        src: Option<&str>,
        dst: Option<&str>,
        dst_path: Option<&str>,
    ) -> JournalEntryInput {
        JournalEntryInput {
            op_group_id: group.into(),
            op_type: JournalOpType::Backup,
            state,
            host_id: host_id.map(str::to_string),
            asset_id,
            file_id,
            src_storage_id: src.map(str::to_string),
            src_rel_path: Some("2026/a.jpg".into()),
            dst_storage_id: dst.map(str::to_string),
            dst_rel_path: dst_path.map(str::to_string),
            expected_algo: Some("blake3".into()),
            expected_hash: Some("deadbeef".into()),
            actual_hash: None,
            byte_size: Some(2048),
            error_message: None,
        }
    }

    #[test]
    fn zero_and_multi_pending_transitions_match_partial_index_bidirectionally() {
        let db = Database::open_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot");
        let sk_bak = seed_storage(&db, "bak_1", "backup");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let a2 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let f1 = seed_file(&db, sk_hot, "j1111", "2026/a.jpg", a1.id);
        let f2 = seed_file(&db, sk_hot, "j2222", "2026/b.jpg", a2.id);

        // 0 pending initially: partial index and pending table both empty and consistent.
        let c0 = db.verify_journal_pending_consistency().unwrap();
        assert!(c0.is_consistent());
        assert!(c0.open_history_ids.is_empty());
        assert_eq!(db.count_pending_journal().unwrap(), 0);

        // Start 2 operations (planned): both appear in journal_open AND journal_pending with resolved storage keys.
        let id1 = db
            .insert_journal_entry(&sample_input(
                "grp-1",
                JournalState::Planned,
                Some("pc-1"),
                Some(a1.id),
                Some(f1),
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/a.jpg"),
            ))
            .unwrap();
        let id2 = db
            .insert_journal_entry(&sample_input(
                "grp-1",
                JournalState::Planned,
                Some("pc-1"),
                Some(a2.id),
                Some(f2),
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/b.jpg"),
            ))
            .unwrap();

        let c_open = db.verify_journal_pending_consistency().unwrap();
        assert!(c_open.is_consistent());
        assert_eq!(c_open.open_history_ids, vec![id2, id1]);
        assert_eq!(c_open.pending_ids, vec![id2, id1]);

        let pend_rows = db.list_pending_journal(None).unwrap();
        assert_eq!(pend_rows.len(), 2);
        assert_eq!(pend_rows[1].id, id1);
        assert_eq!(pend_rows[1].src_key, Some(sk_hot));
        assert_eq!(pend_rows[1].dst_key, Some(sk_bak));

        // Progress id1: planned -> copied -> verified (stays in journal_pending & journal_open).
        db.update_journal_state(id1, JournalState::Copied, None, None)
            .unwrap();
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
        db.update_journal_state(id1, JournalState::Verified, Some("deadbeef"), None)
            .unwrap();
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());

        // Fail id2: removed from journal_pending, kept in journal_history as 'failed' for review.
        db.update_journal_state(id2, JournalState::Failed, None, Some("disk timeout"))
            .unwrap();
        let c_after_fail = db.verify_journal_pending_consistency().unwrap();
        assert!(c_after_fail.is_consistent());
        assert_eq!(c_after_fail.open_history_ids, vec![id1]);
        assert_eq!(db.list_failed_journal_ids_by_group("grp-1").unwrap(), vec![id2]);

        // Commit id1: removed from journal_pending, 0 pending left!
        db.update_journal_state(id1, JournalState::Committed, None, None)
            .unwrap();
        let c_done = db.verify_journal_pending_consistency().unwrap();
        assert!(c_done.is_consistent());
        assert!(c_done.open_history_ids.is_empty());
        assert_eq!(db.count_pending_journal().unwrap(), 0);

        // Retry id2 with a NEW journal ID (committed for same dst) automatically marks failed id2 as 'resolved'!
        let id3 = db
            .insert_journal_entry(&sample_input(
                "grp-2",
                JournalState::Committed,
                Some("pc-1"),
                Some(a2.id),
                Some(f2),
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/b.jpg"),
            ))
            .unwrap();
        assert!(id3 > id2);
        let row2 = db.get_journal_entry(id2).unwrap().unwrap();
        assert_eq!(row2.state, "resolved");
        assert!(row2
            .error_message
            .as_deref()
            .unwrap()
            .contains("resolved by subsequent committed copy"));
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }

    #[test]
    fn guards_double_resume_pending_fk_deletion_and_unknown_storage() {
        let db = Database::open_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot");
        seed_storage(&db, "bak_1", "backup");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let f1 = seed_file(&db, sk_hot, "g1111", "2026/g.jpg", a1.id);

        // 1. Unknown dst_storage_id MUST be rejected Fail Closed for open entry (nothing inserted).
        assert!(db
            .insert_journal_entry(&sample_input(
                "grp-bad",
                JournalState::Planned,
                Some("pc-1"),
                Some(a1.id),
                Some(f1),
                Some("hot_1"),
                Some("no_such_storage"),
                Some("2026/g.jpg"),
            ))
            .is_err());
        assert_eq!(db.count_pending_journal().unwrap(), 0);
        assert!(db.list_journal_entries(&JournalFilter::default()).unwrap().is_empty());

        // 2. While pending, deleting referenced file/asset/host/storage is blocked by journal_pending FKs!
        let id1 = db
            .insert_journal_entry(&sample_input(
                "grp-live",
                JournalState::Planned,
                Some("pc-1"),
                Some(a1.id),
                Some(f1),
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/g.jpg"),
            ))
            .unwrap();
        assert!(db.conn().execute("DELETE FROM files WHERE id = ?1", params![f1]).is_err());
        assert!(db.conn().execute("DELETE FROM hosts WHERE id = 'pc-1'", []).is_err());

        // 3. Backward state rewind (copied -> planned) MUST be refused.
        db.update_journal_state(id1, JournalState::Copied, None, None)
            .unwrap();
        assert!(db
            .update_journal_state(id1, JournalState::Planned, None, None)
            .is_err());

        // 4. Commit releases pending FK; double-resume (committed -> planned/committed) MUST be refused!
        db.update_journal_state(id1, JournalState::Committed, None, None)
            .unwrap();
        assert!(db
            .update_journal_state(id1, JournalState::Planned, None, None)
            .is_err());
        assert!(db
            .update_journal_state(id1, JournalState::Committed, None, None)
            .is_err());

        // 5. After terminal transition, deleting the file succeeds while journal_history preserves the snapshot!
        db.conn()
            .execute("DELETE FROM files WHERE id = ?1", params![f1])
            .unwrap();
        let hist = db.get_journal_entry(id1).unwrap().unwrap();
        assert_eq!(hist.file_id, Some(f1));
        assert_eq!(hist.state, "committed");

        // 6. Failed entry cannot be reopened to planned/committed, only resolved/ignored.
        let id_fail = db
            .insert_journal_entry(&sample_input(
                "grp-fail",
                JournalState::Failed,
                Some("pc-1"),
                Some(a1.id),
                None,
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/fail.jpg"),
            ))
            .unwrap();
        assert!(db
            .update_journal_state(id_fail, JournalState::Planned, None, None)
            .is_err());
        assert!(db
            .update_journal_state(id_fail, JournalState::Committed, None, None)
            .is_err());
        db.update_journal_state(id_fail, JournalState::Ignored, None, Some("reviewed"))
            .unwrap();
        assert_eq!(db.get_journal_entry(id_fail).unwrap().unwrap().state, "ignored");
        assert!(db.verify_journal_pending_consistency().unwrap().is_consistent());
    }

    #[test]
    fn review_p1_resolve_prior_failed_requires_matching_op_type_algo_and_content_hash() {
        let db = Database::open_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot");
        seed_storage(&db, "bak_1", "backup");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let f1 = seed_file(&db, sk_hot, "p1hash", "2026/a.jpg", a1.id);

        // Group A: failed backup of content 'deadbeef' to bak_1/2026/a.jpg.
        let fail_a = db
            .insert_journal_entry(&sample_input(
                "grp-A",
                JournalState::Failed,
                Some("pc-1"),
                Some(a1.id),
                Some(f1),
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/a.jpg"),
            ))
            .unwrap();

        // 1. Direct Committed insert with DIFFERENT content ('cafebabe') reusing the same path
        //    MUST NOT resolve Group A's failed entry!
        let mut diff_direct = sample_input(
            "grp-B-direct",
            JournalState::Committed,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/a.jpg"),
        );
        diff_direct.expected_hash = Some("cafebabe".into());
        diff_direct.actual_hash = Some("cafebabe".into());
        db.insert_journal_entry(&diff_direct).unwrap();
        assert_eq!(db.get_journal_entry(fail_a).unwrap().unwrap().state, "failed");
        assert_eq!(db.list_failed_journal_ids_by_group("grp-A").unwrap(), vec![fail_a]);

        // 2. State transition (Planned -> Committed) with DIFFERENT content reusing the same path
        //    MUST ALSO NOT resolve Group A's failed entry!
        let mut diff_open = diff_direct.clone();
        diff_open.op_group_id = "grp-B-update".into();
        diff_open.state = JournalState::Planned;
        diff_open.actual_hash = None;
        let open_diff_id = db.insert_journal_entry(&diff_open).unwrap();
        db.update_journal_state(open_diff_id, JournalState::Committed, Some("cafebabe"), None)
            .unwrap();
        assert_eq!(db.get_journal_entry(fail_a).unwrap().unwrap().state, "failed");

        // 3. Same content ('deadbeef') via state transition (Planned -> Committed) DOES resolve Group A!
        let retry_open = sample_input(
            "grp-A-retry-update",
            JournalState::Planned,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/a.jpg"),
        );
        let retry_id = db.insert_journal_entry(&retry_open).unwrap();
        db.update_journal_state(retry_id, JournalState::Committed, Some("deadbeef"), None)
            .unwrap();
        assert_eq!(db.get_journal_entry(fail_a).unwrap().unwrap().state, "resolved");
        assert!(db.list_failed_journal_ids_by_group("grp-A").unwrap().is_empty());

        // 4. Direct Committed insert with same op_type + algo + hash also resolves a new failed entry,
        //    while different op_type does NOT.
        let fail_c = db
            .insert_journal_entry(&sample_input(
                "grp-C",
                JournalState::Failed,
                Some("pc-1"),
                Some(a1.id),
                Some(f1),
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/c.jpg"),
            ))
            .unwrap();
        let mut wrong_op = sample_input(
            "grp-C-wrong-op",
            JournalState::Committed,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/c.jpg"),
        );
        wrong_op.op_type = JournalOpType::Move;
        db.insert_journal_entry(&wrong_op).unwrap();
        assert_eq!(db.get_journal_entry(fail_c).unwrap().unwrap().state, "failed");

        let right_direct = sample_input(
            "grp-C-right-direct",
            JournalState::Committed,
            Some("pc-1"),
            Some(a1.id),
            Some(f1),
            Some("hot_1"),
            Some("bak_1"),
            Some("2026/c.jpg"),
        );
        db.insert_journal_entry(&right_direct).unwrap();
        assert_eq!(db.get_journal_entry(fail_c).unwrap().unwrap().state, "resolved");
    }

    #[test]
    fn review_p2_terminal_transition_fails_closed_if_pending_row_missing_and_allows_failed_resolution() {
        let db = Database::open_in_memory().unwrap();
        seed_host(&db, "pc-1");
        let sk_hot = seed_storage(&db, "hot_1", "hot");
        seed_storage(&db, "bak_1", "backup");
        let a1 = db.create_asset(&CreateAssetInput::default()).unwrap();
        let f1 = seed_file(&db, sk_hot, "p2hash", "2026/p2.jpg", a1.id);

        // 1. Insert open entry, then simulate corruption by deleting only the journal_pending row.
        let id_open = db
            .insert_journal_entry(&sample_input(
                "grp-corrupt",
                JournalState::Planned,
                Some("pc-1"),
                Some(a1.id),
                Some(f1),
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/p2.jpg"),
            ))
            .unwrap();
        db.conn()
            .execute("DELETE FROM journal_pending WHERE id = ?1", params![id_open])
            .unwrap();
        assert!(!db.verify_journal_pending_consistency().unwrap().is_consistent());

        // Terminal transition MUST fail closed and roll back journal_history so inconsistency remains visible!
        let err = db
            .update_journal_state(id_open, JournalState::Committed, Some("deadbeef"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing its journal_pending row"), "got: {err}");
        assert_eq!(db.get_journal_entry(id_open).unwrap().unwrap().state, "planned");
        assert!(!db.verify_journal_pending_consistency().unwrap().is_consistent());

        // 2. Legitimate terminal review transitions (failed -> resolved / ignored) with no pending row MUST succeed.
        let id_f1 = db
            .insert_journal_entry(&sample_input(
                "grp-f1",
                JournalState::Failed,
                Some("pc-1"),
                Some(a1.id),
                None,
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/f1.jpg"),
            ))
            .unwrap();
        let id_f2 = db
            .insert_journal_entry(&sample_input(
                "grp-f2",
                JournalState::Failed,
                Some("pc-1"),
                Some(a1.id),
                None,
                Some("hot_1"),
                Some("bak_1"),
                Some("2026/f2.jpg"),
            ))
            .unwrap();
        db.update_journal_state(id_f1, JournalState::Resolved, None, Some("manually fixed"))
            .unwrap();
        db.update_journal_state(id_f2, JournalState::Ignored, None, Some("accepted"))
            .unwrap();
        assert_eq!(db.get_journal_entry(id_f1).unwrap().unwrap().state, "resolved");
        assert_eq!(db.get_journal_entry(id_f2).unwrap().unwrap().state, "ignored");
    }
}
