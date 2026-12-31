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
    let key = super::storage::lookup_storage_key(tx, raw).optional()?;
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

/// Record a DB-commit error message on a `verified` journal entry WITHOUT transitioning it out of
/// `verified` or deleting its `journal_pending` reference, so recovery (`D10b`) and migration
/// gates (`D11b`) continue tracking the incomplete operation after source removal.
pub(crate) fn record_commit_error_preserving_verified_pending(
    conn: &rusqlite::Connection,
    journal_id: i64,
    actual_hash: Option<&str>,
    error_message: &str,
) {
    if let Ok(now) = now_utc_ns() {
        let _ = conn.execute(
            "UPDATE journal_history
             SET actual_hash = COALESCE(?1, actual_hash),
                 error_message = ?2,
                 updated_at = ?3
             WHERE id = ?4 AND state = 'verified'",
            params![actual_hash, error_message, now, journal_id],
        );
    }
}

/// Commit an open journal entry inside an existing write transaction.
pub(super) fn commit_journal_in_tx(
    tx: &Transaction<'_>,
    id: i64,
    actual_hash: Option<&str>,
    now_ns: i64,
) -> DbResult<()> {
    transition_journal_state_in_tx(tx, id, JournalState::Committed, actual_hash, None, now_ns)
}

/// Mark a single `failed` journal entry as `resolved` inside an existing transaction,
/// appending `resolve_note` to any existing `error_message`.
pub(super) fn resolve_failed_journal_by_id_in_tx(
    tx: &Transaction<'_>,
    failed_id: i64,
    resolve_note: &str,
    now_ns: i64,
) -> DbResult<usize> {
    let updated = tx.execute(
        "UPDATE journal_history
         SET state = 'resolved',
             error_message = CASE
                 WHEN error_message IS NULL OR error_message = '' THEN ?1
                 ELSE error_message || ' | ' || ?1
             END,
             updated_at = ?2
         WHERE id = ?3 AND state = 'failed'",
        params![resolve_note, now_ns, failed_id],
    )?;
    Ok(updated)
}

/// Mark `failed` journal entries matching `(src_storage_id, src_rel_path)` as `resolved`
/// inside an existing transaction, optionally excluding a specific `journal_id`.
pub(super) fn resolve_failed_journals_for_src_in_tx(
    tx: &Transaction<'_>,
    src_storage_id: &str,
    src_rel_path: &str,
    exclude_journal_id: Option<i64>,
    resolve_note: &str,
    now_ns: i64,
) -> DbResult<usize> {
    let updated = match exclude_journal_id {
        Some(excluded_id) => tx.execute(
            "UPDATE journal_history
             SET state = 'resolved',
                 error_message = CASE
                     WHEN error_message IS NULL OR error_message = '' THEN ?1
                     ELSE error_message || ' | ' || ?1
                 END,
                 updated_at = ?2
             WHERE state = 'failed'
               AND src_storage_id = ?3
               AND src_rel_path = ?4
               AND id != ?5",
            params![resolve_note, now_ns, src_storage_id, src_rel_path, excluded_id],
        )?,
        None => tx.execute(
            "UPDATE journal_history
             SET state = 'resolved',
                 error_message = CASE
                     WHEN error_message IS NULL OR error_message = '' THEN ?1
                     ELSE error_message || ' | ' || ?1
                 END,
                 updated_at = ?2
             WHERE state = 'failed'
               AND src_storage_id = ?3
               AND src_rel_path = ?4",
            params![resolve_note, now_ns, src_storage_id, src_rel_path],
        )?,
    };
    Ok(updated)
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
        self.list_journal_entries_for_group(filter, None)
    }

    pub(crate) fn list_journal_entries_for_group(
        &self,
        filter: &JournalFilter,
        op_group_id: Option<&str>,
    ) -> DbResult<Vec<JournalRow>> {
        let mut sql = String::from(
            "SELECT id, op_group_id, op_type, state, host_id, asset_id, file_id,
                    src_storage_id, src_rel_path, dst_storage_id, dst_rel_path,
                    expected_algo, expected_hash, actual_hash, byte_size, error_message,
                    created_at, updated_at
             FROM journal_history
             WHERE 1 = 1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(gid) = op_group_id {
            sql.push_str(" AND op_group_id = ?");
            binds.push(gid.to_string().into());
        }
        if let Some(op) = &filter.op_type {
            let norm = op.trim().to_ascii_lowercase();
            if norm == "import" {
                sql.push_str(" AND LOWER(op_type) IN ('import', 'ingest')");
            } else {
                sql.push_str(" AND LOWER(op_type) = LOWER(?)");
                binds.push(norm.into());
            }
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

    /// Count live pending operations in `journal_pending` belonging to `op_group_id`.
    pub fn count_pending_journal_for_group(&self, op_group_id: &str) -> DbResult<i64> {
        self.conn
            .query_row(
                "SELECT COUNT(*)
                 FROM journal_pending p
                 JOIN journal_history h ON h.id = p.id
                 WHERE h.op_group_id = ?1",
                params![op_group_id],
                |r| r.get(0),
            )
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

    /// Scoped variant of [`Self::verify_journal_pending_consistency`] restricted to a single
    /// `op_group_id` within one read snapshot.
    pub fn verify_journal_pending_consistency_for_group(
        &self,
        op_group_id: &str,
    ) -> DbResult<JournalConsistencyReport> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let mut open_stmt = tx.prepare(
            "SELECT id FROM journal_history
             WHERE op_group_id = ?1
               AND state IN ('planned', 'copied', 'verified')
             ORDER BY id DESC",
        )?;
        let open_history_ids: Vec<i64> = open_stmt
            .query_map(params![op_group_id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let mut pend_stmt = tx.prepare(
            "SELECT p.id
             FROM journal_pending p
             JOIN journal_history h ON h.id = p.id
             WHERE h.op_group_id = ?1
             ORDER BY p.id DESC",
        )?;
        let pending_ids: Vec<i64> = pend_stmt
            .query_map(params![op_group_id], |r| r.get(0))?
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
mod tests;
