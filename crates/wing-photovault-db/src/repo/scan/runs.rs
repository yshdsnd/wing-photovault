use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use wing_photovault_core::model::HashAlgorithm;

use crate::error::{DbError, DbResult};
use crate::model::{ExistingFileSig, ReconcileOutcome, Relocation, ScanRunSummary};
use crate::repo::assets::bump_catalog_generation;
use crate::repo::storage::require_storage_key;
use crate::repo::time::now_utc_ns;
use crate::Database;

/// Validates inside the caller's write transaction that `scan_run_id` exists, targets a concrete
/// `storage_key`, is currently `'running'`, and has NOT been superseded by a newer scan on the
/// same storage. Returns `(storage_key, started_at)`.
pub(super) fn validate_scan_run_for_write_in_tx(
    tx: &rusqlite::Connection,
    scan_run_id: i64,
) -> DbResult<(i64, i64)> {
    let run_row: Option<(Option<i64>, String, i64)> = tx
        .query_row(
            "SELECT storage_key, status, started_at FROM scan_runs WHERE id = ?1",
            params![scan_run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((run_sk, run_status, run_started_at)) = run_row else {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: unknown scan_run_id #{scan_run_id}"
        )));
    };
    let Some(sk) = run_sk else {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: scan_run_id #{scan_run_id} has no target storage_key"
        )));
    };
    if run_status != "running" {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: scan_run_id #{scan_run_id} has non-active status '{run_status}' (expected 'running')"
        )));
    }
    let newer_run: Option<i64> = tx
        .query_row(
            "SELECT id FROM scan_runs
             WHERE storage_key = ?1
               AND (started_at > ?2 OR (started_at = ?2 AND id > ?3))
             LIMIT 1",
            params![sk, run_started_at, scan_run_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(newer_id) = newer_run {
        return Err(DbError::InvalidInput(format!(
            "refusing scan write: scan_run_id #{scan_run_id} is superseded by newer scan_run_id #{newer_id} on storage_key {sk}"
        )));
    }
    Ok((sk, run_started_at))
}

impl Database {
    // -----------------------------------------------------------------------
    // Duplicate / Content Pre-filtering (for parallel ingest & scan)
    // -----------------------------------------------------------------------

    pub fn load_present_content_sizes(&self) -> DbResult<HashSet<u64>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT c.byte_size
             FROM contents c
             JOIN files f ON f.content_id = c.id
             WHERE f.presence = 'present'",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        let mut set = HashSet::new();
        for r in rows {
            let sz = r?;
            if sz >= 0 {
                set.insert(sz as u64);
            }
        }
        Ok(set)
    }

    pub fn has_present_content_size(&self, byte_size: u64) -> DbResult<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row([byte_size as i64], |r| r.get(0))?)
    }

    pub fn has_present_content_size_and_partial(
        &self,
        byte_size: u64,
        partial_hash: &str,
    ) -> DbResult<bool> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                CROSS JOIN files f ON f.content_id = c.id
                WHERE c.byte_size = ?1
                  AND (c.partial_hash = ?2 OR c.partial_hash IS NULL)
                  AND f.presence = 'present'
            )",
        )?;
        Ok(stmt.query_row(params![byte_size as i64, partial_hash], |r| r.get(0))?)
    }

    pub fn has_present_content_hash(&self, algo: HashAlgorithm, hash_hex: &str) -> DbResult<bool> {
        let exists: i64 = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM contents c
                JOIN files f ON f.content_id = c.id
                WHERE c.hash_algo = ?1
                  AND c.hash_hex = ?2
                  AND f.presence = 'present'
            )",
            params![algo.as_str(), hash_hex],
            |r| r.get(0),
        )?;
        Ok(exists != 0)
    }

    // -----------------------------------------------------------------------
    // Scan Runs & Incremental File Index
    // -----------------------------------------------------------------------

    pub fn start_scan_run(&self, storage_id: &str, mode: &str) -> DbResult<i64> {
        let sk = require_storage_key(&self.conn, storage_id)?;
        let now = now_utc_ns()?;
        self.conn.execute(
            "INSERT INTO scan_runs (storage_key, started_at, mode, status)
             VALUES (?1, ?2, ?3, 'running')",
            params![sk, now, mode],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn finish_scan_run(&self, summary: &ScanRunSummary, message: Option<&str>) -> DbResult<()> {
        let now = now_utc_ns()?;
        self.conn.execute(
            "UPDATE scan_runs
             SET finished_at = ?1,
                 status = ?2,
                 files_scanned = ?3,
                 files_added = ?4,
                 files_updated = ?5,
                 files_skipped = ?6,
                 files_missing = ?7,
                 bytes_hashed = ?8,
                 error_count = ?9,
                 message = ?10
             WHERE id = ?11",
            params![
                now,
                summary.status,
                summary.files_scanned as i64,
                summary.files_added as i64,
                summary.files_updated as i64,
                summary.files_skipped as i64,
                summary.files_missing as i64,
                summary.bytes_hashed as i64,
                summary.error_count as i64,
                message,
                summary.scan_run_id,
            ],
        )?;
        Ok(())
    }

    pub fn scan_file_count(&self, storage_id: &str) -> DbResult<usize> {
        let sk = require_storage_key(&self.conn, storage_id)?;
        Ok(self.conn.query_row(
            "SELECT count(*) FROM files INDEXED BY idx_files_storage_presence
             WHERE storage_key = ?1 AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
            params![sk],
            |row| row.get(0),
        )?)
    }

    pub fn load_storage_file_index(
        &self,
        storage_id: &str,
    ) -> DbResult<HashMap<String, ExistingFileSig>> {
        let sk = require_storage_key(&self.conn, storage_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT id, rel_path, byte_size, mtime_ns, content_id, asset_id
             FROM files
             WHERE storage_key = ?1
               AND presence = 'present'
               AND role NOT IN ('deleted', 'trashed', 'quarantined')",
        )?;
        let rows = stmt.query_map(params![sk], |r| {
            let rel_path: String = r.get(1)?;
            let sig = ExistingFileSig {
                file_id: r.get(0)?,
                byte_size: r.get::<_, i64>(2)? as u64,
                mtime_ns: r.get(3)?,
                content_id: r.get(4)?,
                asset_id: r.get(5)?,
            };
            Ok((rel_path, sig))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }
        Ok(map)
    }

    /// Updates existence check timestamp (`last_seen_at`) WITHOUT overwriting `last_verified_at`.
    pub fn touch_unchanged_files(&self, file_ids: &[i64], scan_run_id: i64) -> DbResult<()> {
        if file_ids.is_empty() {
            return Ok(());
        }
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (run_sk, _) = validate_scan_run_for_write_in_tx(&tx, scan_run_id)?;
        let mut restored = false;
        {
            let mut check = tx
                .prepare_cached("SELECT storage_key, last_seen_scan_id FROM files WHERE id = ?1")?;
            let mut stmt = tx.prepare_cached(
                "UPDATE files SET last_seen_scan_id = ?1, last_seen_at = ?2, updated_at = ?2
                 WHERE id = ?3 AND presence = 'present'",
            )?;
            let mut restore = tx.prepare_cached(
                "UPDATE files SET presence = 'present', last_seen_scan_id = ?1,
                    last_seen_at = ?2, updated_at = ?2 WHERE id = ?3",
            )?;
            for &fid in file_ids {
                if let Some((file_sk, prev_scan_id)) = check
                    .query_row(params![fid], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
                    })
                    .optional()?
                {
                    if file_sk != run_sk {
                        return Err(DbError::InvalidInput(format!(
                            "refusing touch_unchanged_files: file #{fid} belongs to storage_key {file_sk}, not scan_run #{scan_run_id} (storage_key {run_sk})"
                        )));
                    }
                    if let Some(prev) = prev_scan_id {
                        if prev > scan_run_id {
                            return Err(DbError::InvalidInput(format!(
                                "refusing touch_unchanged_files: file #{fid} was already observed by newer scan_run #{prev} (> #{scan_run_id})"
                            )));
                        }
                    }
                }
                if stmt.execute(params![scan_run_id, now, fid])? == 0 {
                    restored |= restore.execute(params![scan_run_id, now, fid])? > 0;
                }
            }
        }
        if restored {
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Mark Unseen as Missing (Fail Closed: offline/unobserved != missing)
    // -----------------------------------------------------------------------

    /// Mark present files on `storage_id` not seen in `scan_run_id` as `'missing'`.
    ///
    /// **Fail Closed (Safety Invariant #5)**: refuses if `storage_id` is retired, unobserved,
    /// offline, or failed on `host_id` (`mount_probe.state != 'online'`). Offline is NEVER missing.
    pub fn mark_unseen_as_missing(
        &self,
        storage_id: &str,
        host_id: &str,
        scan_run_id: i64,
    ) -> DbResult<u64> {
        self.sweep(storage_id, host_id, scan_run_id, None)
            .map(|(count, _)| count)
    }

    /// Called only after successful, untruncated discovery and live mount verification.
    pub fn reconcile_scan_with_control<F>(
        &self,
        storage_id: &str,
        host_id: &str,
        scan_run_id: i64,
        root: &std::path::Path,
        on_progress: F,
    ) -> DbResult<ReconcileOutcome>
    where
        F: FnMut(u64, u64) -> ControlFlow<()>,
    {
        if !self.cache_scan_identities_with_control(host_id, scan_run_id, root, on_progress)? {
            return Ok(ReconcileOutcome::Interrupted);
        }
        let (files_missing, relocations) =
            self.sweep(storage_id, host_id, scan_run_id, Some(root))?;
        Ok(ReconcileOutcome::Completed {
            files_missing,
            relocations,
        })
    }

    /// Called only after successful, untruncated discovery and live mount verification.
    pub fn reconcile_scan(
        &self,
        storage_id: &str,
        host_id: &str,
        scan_run_id: i64,
        root: &std::path::Path,
    ) -> DbResult<(u64, Vec<Relocation>)> {
        match self.reconcile_scan_with_control(storage_id, host_id, scan_run_id, root, |_, _| {
            ControlFlow::Continue(())
        })? {
            ReconcileOutcome::Completed {
                files_missing,
                relocations,
            } => Ok((files_missing, relocations)),
            ReconcileOutcome::Interrupted => {
                unreachable!("non-interrupting reconcile callback must not return Interrupted")
            }
        }
    }

    fn sweep(
        &self,
        storage_id: &str,
        host_id: &str,
        scan_run_id: i64,
        root: Option<&std::path::Path>,
    ) -> DbResult<(u64, Vec<crate::Relocation>)> {
        let now = now_utc_ns()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let row: Option<(i64, i64)> = tx
            .query_row(
                "SELECT storage_key, retired FROM storage_config WHERE id = ?1",
                params![storage_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((sk, retired)) = row else {
            return Err(DbError::InvalidInput(format!(
                "unknown storage '{storage_id}'"
            )));
        };
        if retired != 0 {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing on retired storage '{storage_id}'"
            )));
        }
        let probe_state: Option<String> = tx
            .query_row(
                "SELECT state FROM mount_probe WHERE storage_key = ?1 AND host_id = ?2",
                params![sk, host_id],
                |r| r.get(0),
            )
            .optional()?;
        if probe_state.as_deref() != Some("online") {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing on storage '{storage_id}' (host '{host_id}'): observed state is '{}' (offline/unobserved is NOT missing)",
                probe_state.as_deref().unwrap_or("unobserved")
            )));
        }

        // Verify scan_run_id exists, belongs to this exact storage_key, is a full/incremental scan,
        // and has not been superseded by a newer scan on the same storage.
        let run_row: Option<(Option<i64>, String, String, i64)> = tx
            .query_row(
                "SELECT storage_key, mode, status, started_at FROM scan_runs WHERE id = ?1",
                params![scan_run_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((run_sk, run_mode, run_status, run_started_at)) = run_row else {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: unknown scan_run_id #{scan_run_id}"
            )));
        };
        if run_sk != Some(sk) {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} belongs to storage_key {:?}, not '{}' (storage_key {sk})",
                run_sk, storage_id
            )));
        }
        if !matches!(run_mode.as_str(), "full" | "incremental") {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} mode '{run_mode}' is not eligible for missing detection (expected 'full' or 'incremental')"
            )));
        }
        if !matches!(run_status.as_str(), "running" | "completed") {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} has non-eligible status '{run_status}'"
            )));
        }
        let newer_run: Option<i64> = tx
            .query_row(
                "SELECT id FROM scan_runs
                 WHERE storage_key = ?1
                   AND (started_at > ?2 OR (started_at = ?2 AND id > ?3))
                 LIMIT 1",
                params![sk, run_started_at, scan_run_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(newer_id) = newer_run {
            return Err(DbError::InvalidInput(format!(
                "refusing mark_unseen_as_missing: scan_run_id #{scan_run_id} is superseded by newer scan_run_id #{newer_id} on storage '{storage_id}'"
            )));
        }

        let marked = tx.execute(
            "UPDATE files
             SET presence = 'missing', updated_at = ?1
             WHERE storage_key = ?2
               AND presence IN ('present','unconfirmed')
               AND role NOT IN ('deleted', 'trashed', 'quarantined')
               AND (last_seen_scan_id IS NULL OR last_seen_scan_id < ?3)",
            params![now, sk, scan_run_id],
        )? as u64;
        if marked > 0 {
            bump_catalog_generation(&tx)?;
        }
        let relocations = if let Some(root) = root {
            super::relocation::reconcile(&tx, scan_run_id, sk, host_id, root, now)?
        } else {
            vec![]
        };
        let reconciled = relocations.iter().filter(|r| r.reconciled).count() as u64;
        tx.commit()?;
        Ok((marked.saturating_sub(reconciled), relocations))
    }
}
