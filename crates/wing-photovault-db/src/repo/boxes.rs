use super::*;

#[derive(Debug, Clone)]
pub struct QuarantineRecordInput {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub quarantine_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuarantineRecordRow {
    pub id: i64,
    pub file_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub quarantine_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
    pub status: String,
    pub quarantined_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TrashRecordInput {
    pub file_id: i64,
    pub asset_id: Option<i64>,
    pub content_id: i64,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub trash_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
    pub is_last_copy: bool,
    pub expires_at: Option<String>,
}

/// Metadata for restoring a quarantined/trashed file to a different path or filename
/// inside a managed Vault storage.
#[derive(Debug, Clone)]
pub struct VaultRestoreDest {
    pub storage_id: String,
    pub rel_path: String,
    pub file_name: String,
    pub file_stem: String,
    pub ext: String,
    pub byte_size: i64,
    pub mtime_ns: i64,
}

/// How a quarantine/trash restore should update the catalog `files` table.
#[derive(Debug, Clone)]
pub enum RestoreCommitMode {
    /// Restored back to the original `(orig_storage_id, orig_rel_path)`.
    Original,
    /// Restored to a different path/filename inside a managed Vault storage.
    VaultPath(VaultRestoreDest),
    /// Exported/restored outside any managed Vault storage (do not mark `files` present).
    External,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrashRecordRow {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_id: Option<i64>,
    pub orig_storage_id: String,
    pub orig_rel_path: String,
    pub orig_role: String,
    pub trash_path: String,
    pub hash_algo: String,
    pub hash_hex: String,
    pub byte_size: i64,
    pub reason: String,
    pub is_last_copy: bool,
    pub status: String,
    pub trashed_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TrashSummary {
    pub trashed_count: u64,
    pub trashed_bytes: u64,
    pub expired_count: u64,
    pub expired_bytes: u64,
    pub last_copy_count: u64,
}


#[cfg(any(test, feature = "legacy-benchmarks"))]
impl Database {
    /// Record a completed file quarantine and update the `files` row to `role = 'quarantined'`,
    /// `presence = 'missing'` in a single atomic transaction (preserving `asset_id`).
    pub fn commit_quarantine_record(&mut self, input: &QuarantineRecordInput) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO quarantine_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                quarantine_path, hash_algo, hash_hex, byte_size, reason, status, quarantined_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'quarantined', ?12)",
            params![
                input.file_id,
                input.asset_id,
                input.content_id,
                input.orig_storage_id,
                input.orig_rel_path,
                input.orig_role,
                input.quarantine_path,
                input.hash_algo,
                input.hash_hex,
                input.byte_size,
                input.reason,
                now,
            ],
        )?;
        let rec_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE files SET role = 'quarantined', presence = 'missing', updated_at = ?1 WHERE id = ?2",
            params![now, input.file_id],
        )?;
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(rec_id)
    }

    /// Mark a quarantine record as restored and restore the original `files` row (`presence = 'present'`,
    /// `role = orig_role`, preserving `file_id` and `asset_id`).
    pub fn commit_quarantine_restore(&mut self, record_id: i64) -> DbResult<()> {
        self.commit_quarantine_restore_ex(record_id, &RestoreCommitMode::Original, None)?;
        Ok(())
    }

    /// Restore a quarantined file with full support for original path, Vault alternate path/rename,
    /// or external (non-Vault) export, updating `operation_journal` atomically when `journal_id` is given.
    /// Returns the active `files.id` if restored into Vault, or `None` for external export.
    pub fn commit_quarantine_restore_ex(
        &mut self,
        record_id: i64,
        mode: &RestoreCommitMode,
        journal_id: Option<i64>,
    ) -> DbResult<Option<i64>> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let (file_id, asset_id, content_id, orig_role): (i64, Option<i64>, i64, String) =
            tx.query_row(
                "SELECT file_id, asset_id, content_id, orig_role FROM quarantine_records WHERE id = ?1",
                params![record_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        let active_file_id = apply_restore_files_update(
            &tx,
            Some(file_id),
            asset_id,
            Some(content_id),
            &orig_role,
            "quarantined",
            mode,
            &now,
        )?;
        tx.execute(
            "UPDATE quarantine_records
             SET status = 'restored', restored_at = ?1
             WHERE id = ?2",
            params![now, record_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(active_file_id)
    }

    pub fn get_quarantine_record(&self, record_id: i64) -> DbResult<Option<QuarantineRecordRow>> {
        self.conn
            .query_row(
                "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                        quarantine_path, hash_algo, hash_hex, byte_size, reason, status,
                        quarantined_at, restored_at
                 FROM quarantine_records
                 WHERE id = ?1",
                params![record_id],
                |r| {
                    Ok(QuarantineRecordRow {
                        id: r.get(0)?,
                        file_id: r.get(1)?,
                        asset_id: r.get(2)?,
                        content_id: r.get(3)?,
                        orig_storage_id: r.get(4)?,
                        orig_rel_path: r.get(5)?,
                        orig_role: r.get(6)?,
                        quarantine_path: r.get(7)?,
                        hash_algo: r.get(8)?,
                        hash_hex: r.get(9)?,
                        byte_size: r.get(10)?,
                        reason: r.get(11)?,
                        status: r.get(12)?,
                        quarantined_at: r.get(13)?,
                        restored_at: r.get(14)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_quarantine_records(
        &self,
        only_active: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<QuarantineRecordRow>> {
        let mut sql = String::from(
            "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                    quarantine_path, hash_algo, hash_hex, byte_size, reason, status,
                    quarantined_at, restored_at
             FROM quarantine_records",
        );
        if only_active {
            sql.push_str(" WHERE status = 'quarantined'");
        }
        sql.push_str(" ORDER BY id DESC");
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(lim) = limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok(QuarantineRecordRow {
                id: r.get(0)?,
                file_id: r.get(1)?,
                asset_id: r.get(2)?,
                content_id: r.get(3)?,
                orig_storage_id: r.get(4)?,
                orig_rel_path: r.get(5)?,
                orig_role: r.get(6)?,
                quarantine_path: r.get(7)?,
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                byte_size: r.get(10)?,
                reason: r.get(11)?,
                status: r.get(12)?,
                quarantined_at: r.get(13)?,
                restored_at: r.get(14)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }


    /// Record a file moved into `.wing-photovault-trash/` and mark its `files` row
    /// `role = 'trashed', presence = 'missing'` in a single atomic transaction (preserving `asset_id`).
    pub fn commit_trash_record(
        &mut self,
        input: &TrashRecordInput,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO trash_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                status, trashed_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'trashed', ?13, ?14)",
            params![
                input.file_id,
                input.asset_id,
                input.content_id,
                input.orig_storage_id,
                input.orig_rel_path,
                input.orig_role,
                input.trash_path,
                input.hash_algo,
                input.hash_hex,
                input.byte_size,
                input.reason,
                if input.is_last_copy { 1i64 } else { 0i64 },
                now,
                input.expires_at,
            ],
        )?;
        let rec_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE files
             SET role = 'trashed', presence = 'missing', updated_at = ?1
             WHERE id = ?2 AND content_id = ?3",
            params![now, input.file_id, input.content_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(rec_id)
    }

    /// Atomically transition a quarantined file into `trash_records` (`quarantine_records.status = 'trashed'`).
    pub fn commit_quarantine_to_trash(
        &mut self,
        quarantine_id: i64,
        input: &TrashRecordInput,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE quarantine_records
             SET status = 'trashed', restored_at = ?1
             WHERE id = ?2",
            params![now, quarantine_id],
        )?;
        tx.execute(
            "INSERT INTO trash_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                status, trashed_at, expires_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'trashed', ?13, ?14)",
            params![
                input.file_id,
                input.asset_id,
                input.content_id,
                input.orig_storage_id,
                input.orig_rel_path,
                input.orig_role,
                input.trash_path,
                input.hash_algo,
                input.hash_hex,
                input.byte_size,
                input.reason,
                if input.is_last_copy { 1i64 } else { 0i64 },
                now,
                input.expires_at,
            ],
        )?;
        let rec_id = tx.last_insert_rowid();
        // Only mark the `files` row as trashed if it still belongs to this exact quarantined
        // content (never clobber a healthy replacement row created by `conflict --resolve use-backup`).
        tx.execute(
            "UPDATE files
             SET role = 'trashed', presence = 'missing', updated_at = ?1
             WHERE id = ?2 AND content_id = ?3 AND role = 'quarantined'",
            params![now, input.file_id, input.content_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(rec_id)
    }

    /// Restore a trashed file back to `presence = 'present'` with its original `role` and `asset_id`.
    pub fn commit_trash_restore(
        &mut self,
        record_id: i64,
        journal_id: Option<i64>,
    ) -> DbResult<()> {
        self.commit_trash_restore_ex(record_id, &RestoreCommitMode::Original, journal_id)?;
        Ok(())
    }

    /// Restore a trashed file with full support for original path, Vault alternate path/rename,
    /// or external (non-Vault) export, updating `operation_journal` atomically when `journal_id` is given.
    /// Returns the active `files.id` if restored into Vault, or `None` for external export.
    pub fn commit_trash_restore_ex(
        &mut self,
        record_id: i64,
        mode: &RestoreCommitMode,
        journal_id: Option<i64>,
    ) -> DbResult<Option<i64>> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let (file_id, asset_id, content_id, orig_role): (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            String,
        ) = tx.query_row(
            "SELECT file_id, asset_id, content_id, orig_role FROM trash_records WHERE id = ?1",
            params![record_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let active_file_id = apply_restore_files_update(
            &tx,
            file_id,
            asset_id,
            content_id,
            &orig_role,
            "trashed",
            mode,
            &now,
        )?;
        tx.execute(
            "UPDATE trash_records
             SET status = 'restored', restored_at = ?1
             WHERE id = ?2",
            params![now, record_id],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(active_file_id)
    }

    /// Atomically transition a trashed file back into `quarantine_records` (`trash_records.status = 'quarantined'`).
    /// Works for both records originally moved from quarantine and records put directly via `trash --put`.
    pub fn commit_trash_to_quarantine(
        &mut self,
        trash_id: i64,
        quarantine_path: &str,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        struct TrashToQuarantineSrc {
            file_id: Option<i64>,
            asset_id: Option<i64>,
            content_id: Option<i64>,
            orig_storage_id: String,
            orig_rel_path: String,
            orig_role: String,
            hash_algo: String,
            hash_hex: String,
            byte_size: i64,
            reason: String,
        }
        let src = tx.query_row(
            "SELECT file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                    hash_algo, hash_hex, byte_size, reason
             FROM trash_records
             WHERE id = ?1",
            params![trash_id],
            |r| {
                Ok(TrashToQuarantineSrc {
                    file_id: r.get(0)?,
                    asset_id: r.get(1)?,
                    content_id: r.get(2)?,
                    orig_storage_id: r.get(3)?,
                    orig_rel_path: r.get(4)?,
                    orig_role: r.get(5)?,
                    hash_algo: r.get(6)?,
                    hash_hex: r.get(7)?,
                    byte_size: r.get(8)?,
                    reason: r.get(9)?,
                })
            },
        )?;

        let (Some(fid), Some(cid)) = (src.file_id, src.content_id) else {
            return Err(DbError::InvalidInput(format!(
                "trash record #{trash_id} is missing file_id or content_id (cannot transition to quarantine)"
            )));
        };

        let q_reason = src
            .reason
            .strip_prefix("quarantine:")
            .map(str::to_string)
            .unwrap_or_else(|| format!("trash:{}", src.reason));

        tx.execute(
            "UPDATE trash_records
             SET status = 'quarantined', restored_at = ?1
             WHERE id = ?2",
            params![now, trash_id],
        )?;
        tx.execute(
            "INSERT INTO quarantine_records (
                file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                quarantine_path, hash_algo, hash_hex, byte_size, reason, status, quarantined_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'quarantined', ?12)",
            params![
                fid,
                src.asset_id,
                cid,
                src.orig_storage_id,
                src.orig_rel_path,
                src.orig_role,
                quarantine_path,
                src.hash_algo,
                src.hash_hex,
                src.byte_size,
                q_reason,
                now,
            ],
        )?;
        let qrec_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE files
             SET role = 'quarantined', presence = 'missing', updated_at = ?1
             WHERE id = ?2 AND content_id = ?3 AND role = 'trashed'",
            params![now, fid, cid],
        )?;
        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }
        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok(qrec_id)
    }

    /// Atomically mark a trashed file as permanently deleted, remove its `files` row (unless
    /// referenced by `quarantine_records`), clean up orphaned `assets`/`contents`, and commit
    /// its `operation_journal` row.
    pub fn commit_trash_permanent_delete(
        &mut self,
        record_id: i64,
        journal_id: Option<i64>,
    ) -> DbResult<(u64, u64)> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let (file_id, asset_id, content_id): (Option<i64>, Option<i64>, Option<i64>) = tx.query_row(
            "SELECT file_id, asset_id, content_id FROM trash_records WHERE id = ?1",
            params![record_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;

        tx.execute(
            "UPDATE trash_records
             SET status = 'deleted', deleted_at = ?1, file_id = NULL, asset_id = NULL, content_id = NULL
             WHERE id = ?2",
            params![now, record_id],
        )?;

        let mut target_asset_id = asset_id;
        if let (Some(fid), Some(cid)) = (file_id, content_id) {
            // Only remove/mark the `files` row if it STILL points to this exact trashed content.
            // If `conflict --resolve use-backup` reused `files.id` for the healthy restored file,
            // its `content_id` differs (and `role != 'trashed'`), so we MUST NOT touch it!
            let row_asset_id: Option<Option<i64>> = tx
                .query_row(
                    "SELECT asset_id FROM files WHERE id = ?1 AND content_id = ?2 AND role = 'trashed' LIMIT 1",
                    params![fid, cid],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(fid_asset_id) = row_asset_id {
                if target_asset_id.is_none() {
                    target_asset_id = fid_asset_id;
                }
                tx.execute(
                    "UPDATE operation_journal SET file_id = NULL WHERE file_id = ?1",
                    params![fid],
                )?;
                let has_quarantine_ref: bool = tx
                    .query_row(
                        "SELECT 1 FROM quarantine_records WHERE file_id = ?1 LIMIT 1",
                        params![fid],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if has_quarantine_ref {
                    tx.execute(
                        "UPDATE files SET role = 'deleted', presence = 'missing', updated_at = ?1 WHERE id = ?2 AND content_id = ?3 AND role = 'trashed'",
                        params![now, fid, cid],
                    )?;
                } else {
                    tx.execute(
                        "DELETE FROM files WHERE id = ?1 AND content_id = ?2 AND role = 'trashed'",
                        params![fid, cid],
                    )?;
                }
            }
        }

        // Targeted O(log N) orphan cleanup for ONLY the affected asset_id / content_id instead of
        // full-table scans over `assets`, `contents`, and `operation_journal` on every deleted file.
        let mut deleted_orphan_assets = 0u64;
        if let Some(aid) = target_asset_id {
            let still_referenced: bool = tx
                .query_row(
                    "SELECT 1 FROM files WHERE asset_id = ?1
                     UNION ALL
                     SELECT 1 FROM quarantine_records WHERE asset_id = ?1
                     UNION ALL
                     SELECT 1 FROM trash_records WHERE status = 'trashed' AND asset_id = ?1
                     LIMIT 1",
                    params![aid],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !still_referenced {
                tx.execute(
                    "UPDATE operation_journal SET asset_id = NULL WHERE asset_id = ?1",
                    params![aid],
                )?;
                deleted_orphan_assets = tx.execute(
                    "DELETE FROM assets WHERE id = ?1",
                    params![aid],
                )? as u64;
            }
        }

        let mut deleted_orphan_contents = 0u64;
        if let Some(cid) = content_id {
            let still_referenced: bool = tx
                .query_row(
                    "SELECT 1 FROM files WHERE content_id = ?1
                     UNION ALL
                     SELECT 1 FROM quarantine_records WHERE content_id = ?1
                     UNION ALL
                     SELECT 1 FROM trash_records WHERE status = 'trashed' AND content_id = ?1
                     LIMIT 1",
                    params![cid],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !still_referenced {
                deleted_orphan_contents = tx.execute(
                    "DELETE FROM contents WHERE id = ?1",
                    params![cid],
                )? as u64;
            }
        }

        if let Some(jid) = journal_id {
            tx.execute(
                "UPDATE operation_journal SET state = 'committed', updated_at = ?1 WHERE id = ?2",
                params![now, jid],
            )?;
        }

        bump_catalog_generation_conn(&tx)?;
        tx.commit()?;
        Ok((deleted_orphan_assets, deleted_orphan_contents))
    }

    fn has_trash_table(&self) -> DbResult<bool> {
        let exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'trash_records' LIMIT 1",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        Ok(exists)
    }

    pub fn get_trash_record(&self, record_id: i64) -> DbResult<Option<TrashRecordRow>> {
        if !self.has_trash_table()? {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                        trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                        status, trashed_at, expires_at, restored_at, deleted_at
                 FROM trash_records
                 WHERE id = ?1",
                params![record_id],
                |r| {
                    Ok(TrashRecordRow {
                        id: r.get(0)?,
                        file_id: r.get(1)?,
                        asset_id: r.get(2)?,
                        content_id: r.get(3)?,
                        orig_storage_id: r.get(4)?,
                        orig_rel_path: r.get(5)?,
                        orig_role: r.get(6)?,
                        trash_path: r.get(7)?,
                        hash_algo: r.get(8)?,
                        hash_hex: r.get(9)?,
                        byte_size: r.get(10)?,
                        reason: r.get(11)?,
                        is_last_copy: r.get::<_, i64>(12)? != 0,
                        status: r.get(13)?,
                        trashed_at: r.get(14)?,
                        expires_at: r.get(15)?,
                        restored_at: r.get(16)?,
                        deleted_at: r.get(17)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn list_trash_records(
        &self,
        only_active: bool,
        expired_only: bool,
        now_rfc3339: &str,
        limit: Option<usize>,
    ) -> DbResult<Vec<TrashRecordRow>> {
        if !self.has_trash_table()? {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT id, file_id, asset_id, content_id, orig_storage_id, orig_rel_path, orig_role,
                    trash_path, hash_algo, hash_hex, byte_size, reason, is_last_copy,
                    status, trashed_at, expires_at, restored_at, deleted_at
             FROM trash_records WHERE 1 = 1",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if only_active {
            sql.push_str(" AND status = 'trashed'");
        }
        if expired_only {
            sql.push_str(" AND expires_at IS NOT NULL AND expires_at <= ?");
            binds.push(now_rfc3339.to_string().into());
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(lim) = limit {
            if lim > 0 {
                sql.push_str(" LIMIT ?");
                binds.push((lim as i64).into());
            }
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(binds), |r| {
            Ok(TrashRecordRow {
                id: r.get(0)?,
                file_id: r.get(1)?,
                asset_id: r.get(2)?,
                content_id: r.get(3)?,
                orig_storage_id: r.get(4)?,
                orig_rel_path: r.get(5)?,
                orig_role: r.get(6)?,
                trash_path: r.get(7)?,
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                byte_size: r.get(10)?,
                reason: r.get(11)?,
                is_last_copy: r.get::<_, i64>(12)? != 0,
                status: r.get(13)?,
                trashed_at: r.get(14)?,
                expires_at: r.get(15)?,
                restored_at: r.get(16)?,
                deleted_at: r.get(17)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn trash_summary(&self, now_rfc3339: &str) -> DbResult<TrashSummary> {
        if !self.has_trash_table()? {
            return Ok(TrashSummary::default());
        }
        self.conn
            .query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(byte_size), 0),
                    COALESCE(SUM(CASE WHEN expires_at IS NOT NULL AND expires_at <= ?1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN expires_at IS NOT NULL AND expires_at <= ?1 THEN byte_size ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN is_last_copy != 0 THEN 1 ELSE 0 END), 0)
                 FROM trash_records
                 WHERE status = 'trashed'",
                params![now_rfc3339],
                |r| {
                    Ok(TrashSummary {
                        trashed_count: r.get::<_, i64>(0)?.max(0) as u64,
                        trashed_bytes: r.get::<_, i64>(1)?.max(0) as u64,
                        expired_count: r.get::<_, i64>(2)?.max(0) as u64,
                        expired_bytes: r.get::<_, i64>(3)?.max(0) as u64,
                        last_copy_count: r.get::<_, i64>(4)?.max(0) as u64,
                    })
                },
            )
            .map_err(Into::into)
    }

}

#[allow(clippy::too_many_arguments)]
#[cfg(any(test, feature = "legacy-benchmarks"))]
fn apply_restore_files_update(
    tx: &rusqlite::Transaction<'_>,
    file_id: Option<i64>,
    asset_id: Option<i64>,
    content_id: Option<i64>,
    orig_role: &str,
    expected_hidden_role: &str,
    mode: &RestoreCommitMode,
    now: &str,
) -> DbResult<Option<i64>> {
    match mode {
        RestoreCommitMode::External => Ok(None),
        RestoreCommitMode::Original => {
            if let (Some(fid), Some(cid)) = (file_id, content_id) {
                let updated = tx.execute(
                    "UPDATE files
                     SET role = ?1, presence = 'present', last_seen_at = ?2, last_verified_at = ?2, updated_at = ?2
                     WHERE id = ?3 AND content_id = ?4 AND role = ?5",
                    params![orig_role, now, fid, cid, expected_hidden_role],
                )?;
                if updated > 0 {
                    return Ok(Some(fid));
                }
            }
            Ok(file_id)
        }
        RestoreCommitMode::VaultPath(dest) => {
            let existing_at_dest: Option<i64> = tx
                .query_row(
                    "SELECT id FROM files WHERE storage_id = ?1 AND rel_path = ?2",
                    params![dest.storage_id, dest.rel_path],
                    |r| r.get(0),
                )
                .optional()?;

            if let Some(dest_fid) = existing_at_dest {
                tx.execute(
                    "UPDATE files
                     SET file_name = ?1, file_stem = ?2, ext = ?3, byte_size = ?4, mtime_ns = ?5,
                         content_id = ?6, asset_id = ?7, role = ?8, presence = 'present',
                         last_seen_at = ?9, last_verified_at = ?9, updated_at = ?9
                     WHERE id = ?10",
                    params![
                        dest.file_name,
                        dest.file_stem,
                        dest.ext,
                        dest.byte_size,
                        dest.mtime_ns,
                        content_id,
                        asset_id,
                        orig_role,
                        now,
                        dest_fid,
                    ],
                )?;
                return Ok(Some(dest_fid));
            }

            if let (Some(fid), Some(cid)) = (file_id, content_id) {
                let updated = tx.execute(
                    "UPDATE files
                     SET storage_id = ?1, rel_path = ?2, file_name = ?3, file_stem = ?4, ext = ?5,
                         byte_size = ?6, mtime_ns = ?7, role = ?8, presence = 'present',
                         last_seen_at = ?9, last_verified_at = ?9, updated_at = ?9
                     WHERE id = ?10 AND content_id = ?11 AND role = ?12",
                    params![
                        dest.storage_id,
                        dest.rel_path,
                        dest.file_name,
                        dest.file_stem,
                        dest.ext,
                        dest.byte_size,
                        dest.mtime_ns,
                        orig_role,
                        now,
                        fid,
                        cid,
                        expected_hidden_role,
                    ],
                )?;
                if updated > 0 {
                    return Ok(Some(fid));
                }
            }

            tx.execute(
                "INSERT INTO files (
                    storage_id, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                    role, presence, last_seen_at, last_verified_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, 'present', ?11, ?11, ?11, ?11)",
                params![
                    dest.storage_id,
                    dest.rel_path,
                    dest.file_name,
                    dest.file_stem,
                    dest.ext,
                    dest.byte_size,
                    dest.mtime_ns,
                    content_id,
                    asset_id,
                    orig_role,
                    now,
                ],
            )?;
            Ok(Some(tx.last_insert_rowid()))
        }
    }
}
