use super::*;
impl Database {
    pub fn register_restored_backup_file(
        &mut self,
        dst_storage_id: &str,
        src: &SyncBackupCandidateRow,
        restored_mtime_ns: i64,
        journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = now_utc_ns()?;
        let restored_role = if src.role == "backup" {
            "original"
        } else {
            src.role.as_str()
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO files (
                storage_key, rel_path, file_name, file_stem, ext, byte_size, mtime_ns, ctime_ns,
                content_id, asset_id, role, presence, last_seen_at, last_verified_at,
                created_at, updated_at
             ) VALUES ((SELECT storage_key FROM storage_config WHERE id=?1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'present', ?12, ?12, ?12, ?12)
             ON CONFLICT(storage_key, rel_path) DO UPDATE SET
                byte_size = excluded.byte_size,
                mtime_ns = excluded.mtime_ns,
                content_id = excluded.content_id,
                asset_id = COALESCE(excluded.asset_id, files.asset_id),
                role = excluded.role,
                presence = 'present',
                last_seen_at = excluded.last_seen_at,
                last_verified_at = excluded.last_verified_at,
                updated_at = excluded.updated_at",
            params![
                dst_storage_id,
                src.rel_path,
                src.file_name,
                src.file_stem,
                src.ext,
                src.byte_size as i64,
                restored_mtime_ns,
                src.ctime_ns,
                src.content_id,
                src.asset_id,
                restored_role,
                now,
            ],
        )?;
        let file_id: i64 = tx.query_row(
            "SELECT id FROM files WHERE storage_key=(SELECT storage_key FROM storage_config WHERE id=?1) AND rel_path = ?2",
            params![dst_storage_id, src.rel_path],
            |r| r.get(0),
        )?;
        if let Some(jid) = journal_id {
            journal::transition_journal_state_in_tx(
                &tx,
                jid,
                JournalState::Committed,
                None,
                None,
                now,
            )?;
        }
        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(file_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_conflict_replace_from_backup(
        &mut self,
        quarantine_input: &QuarantineRecordInput,
        src_file_id: i64,
        new_content_id: Option<i64>,
        new_asset_id: Option<i64>,
        new_byte_size: i64,
        new_mtime_ns: i64,
        journal_id: i64,
        actual_hash: &str,
        failed_journal_id: Option<i64>,
    ) -> DbResult<i64> {
        let now = now_utc_ns()?;
        let tx = self.conn.transaction()?;
        let qrec_id = super::retention_records::begin(
            self.host.as_deref(),
            &tx,
            crate::repo::RetentionKind::Quarantine,
            quarantine_input,
            None,
            None,
        )?;

        tx.execute(
            "UPDATE files
             SET content_id = ?1,
                 asset_id = ?2,
                 byte_size = ?3,
                 mtime_ns = ?4,
                 presence = 'present',
                 last_seen_at = ?5,
                 last_verified_at = ?5,
                 updated_at = ?5
             WHERE id = ?6",
            params![
                new_content_id,
                new_asset_id,
                new_byte_size,
                new_mtime_ns,
                now,
                src_file_id,
            ],
        )?;

        transition_journal_state_in_tx(
            &tx,
            journal_id,
            JournalState::Committed,
            Some(actual_hash),
            None,
            now,
        )?;

        let resolve_note =
            format!("resolved via resolve-conflict --mode use-backup (quarantine #{qrec_id})");
        if let Some(fid) = failed_journal_id {
            tx.execute(
                "UPDATE journal_history
                 SET state = 'resolved',
                     error_message = CASE
                         WHEN error_message IS NULL OR error_message = '' THEN ?1
                         ELSE error_message || ' | ' || ?1
                     END,
                     updated_at = ?2
                 WHERE id = ?3 AND state = 'failed'",
                params![resolve_note, now, fid],
            )?;
        }
        // Also close any matching failed backup/copy journal entries for this exact file
        tx.execute(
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
            params![
                resolve_note,
                now,
                quarantine_input.orig_storage_id,
                quarantine_input.orig_rel_path
            ],
        )?;

        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(qrec_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_conflict_rename_src(
        &mut self,
        file_id: i64,
        storage_id: &str,
        new_rel_path: &str,
        new_file_name: &str,
        new_file_stem: &str,
        journal_id: i64,
        failed_journal_id: Option<i64>,
    ) -> DbResult<()> {
        let now = now_utc_ns()?;
        let tx = self.conn.transaction()?;

        let collision: Option<i64> = tx
            .query_row(
                "SELECT id FROM files WHERE storage_key=(SELECT storage_key FROM storage_config WHERE id=?1) AND rel_path = ?2 AND id != ?3",
                params![storage_id, new_rel_path, file_id],
                |r| r.get(0),
            )
            .optional()?;
        if collision.is_some() {
            return Err(DbError::InvalidInput(format!(
                "catalog already has a file at {storage_id}:{new_rel_path}"
            )));
        }

        let old_rel_path: String = tx.query_row(
            "SELECT rel_path FROM files WHERE id = ?1",
            params![file_id],
            |r| r.get(0),
        )?;

        tx.execute(
            "UPDATE files
             SET rel_path = ?1,
                 file_name = ?2,
                 file_stem = ?3,
                 updated_at = ?4
             WHERE id = ?5",
            params![new_rel_path, new_file_name, new_file_stem, now, file_id],
        )?;

        transition_journal_state_in_tx(&tx, journal_id, JournalState::Committed, None, None, now)?;

        let resolve_note =
            format!("resolved via resolve-conflict --mode rename-src (renamed to {new_rel_path})");
        if let Some(fid) = failed_journal_id {
            tx.execute(
                "UPDATE journal_history
                 SET state = 'resolved',
                     error_message = CASE
                         WHEN error_message IS NULL OR error_message = '' THEN ?1
                         ELSE error_message || ' | ' || ?1
                     END,
                     updated_at = ?2
                 WHERE id = ?3 AND state = 'failed'",
                params![resolve_note, now, fid],
            )?;
        }
        tx.execute(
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
            params![resolve_note, now, storage_id, old_rel_path, journal_id],
        )?;

        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(())
    }
    pub fn prune_missing(
        &mut self,
        filter: &PruneMissingFilter,
        dry_run: bool,
    ) -> DbResult<PruneMissingReport> {
        let mut where_clause = String::from("WHERE f.presence = 'missing'");
        let mut bind_values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(s) = &filter.storage_id {
            where_clause.push_str(
                " AND (SELECT id FROM storage_config WHERE storage_key=f.storage_key) = ?",
            );
            bind_values.push(s.clone().into());
        }
        if let Some(raw_prefix) = &filter.path_prefix {
            let norm = normalize_path_prefix(raw_prefix);
            if !norm.is_empty() {
                where_clause.push_str(
                    " AND (LOWER(f.rel_path) = LOWER(?) OR LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\')",
                );
                bind_values.push(norm.clone().into());
                bind_values.push(escape_like_prefix_dir(&norm).into());
            }
        }
        if let Some(p) = &filter.path_contains {
            where_clause.push_str(" AND LOWER(f.rel_path) LIKE LOWER(?) ESCAPE '\\'");
            bind_values.push(escape_like_contains(p).into());
        }
        if let Some(pat) = &filter.path_regex {
            let _ = compile_path_regex(pat)?;
            where_clause.push_str(" AND f.rel_path REGEXP ?");
            bind_values.push(pat.trim().to_string().into());
        }

        // Like v10, keep every quarantine reference, including those moved
        // to trash and later deleted. Only active trash rows protect a file.
        let skipped_sql = format!(
            "SELECT COUNT(*) FROM files f {where_clause}
             AND (
                EXISTS (SELECT 1 FROM retention_history h WHERE h.source_file=f.id AND (h.kind='quarantine' OR h.outcome IS NULL))
                OR EXISTS (SELECT 1 FROM journal_pending p WHERE p.file_id=f.id)
             )"
        );
        let skipped_quarantined: i64 = self.conn.query_row(
            &skipped_sql,
            rusqlite::params_from_iter(bind_values.clone()),
            |r| r.get(0),
        )?;

        let select_sql = format!(
            "SELECT f.id, (SELECT id FROM storage_config WHERE storage_key=f.storage_key), f.rel_path
             FROM files f {where_clause}
             AND NOT EXISTS (SELECT 1 FROM retention_history h WHERE h.source_file=f.id AND (h.kind='quarantine' OR h.outcome IS NULL))
             AND NOT EXISTS (SELECT 1 FROM journal_pending p WHERE p.file_id=f.id)
             ORDER BY (SELECT id FROM storage_config WHERE storage_key=f.storage_key) ASC, f.rel_path ASC"
        );
        let delete_cap = filter.max_delete.filter(|&n| n > 0).unwrap_or(usize::MAX);
        let sample_cap = filter.sample_limit.unwrap_or(usize::MAX).min(delete_cap);
        let mut matched_files: u64 = 0;
        let mut eligible_ids: Vec<i64> = Vec::new();
        let mut sample_paths: Vec<String> = Vec::new();
        {
            let mut stmt = self.conn.prepare(&select_sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind_values), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (file_id, storage_id, rel_path) = row?;
                matched_files += 1;
                if eligible_ids.len() < delete_cap {
                    eligible_ids.push(file_id);
                }
                if sample_paths.len() < sample_cap {
                    let trimmed = rel_path.replace('\\', "/");
                    let clean = trimmed.trim_start_matches('/');
                    sample_paths.push(format!("{storage_id}:/{clean}"));
                }
            }
        }

        if dry_run || eligible_ids.is_empty() {
            return Ok(PruneMissingReport {
                dry_run,
                matched_files,
                skipped_quarantined: skipped_quarantined.max(0) as u64,
                deleted_files: 0,
                deleted_orphan_assets: 0,
                deleted_orphan_contents: 0,
                sample_paths,
            });
        }

        let tx = self.conn.transaction()?;
        let mut deleted_files = 0;
        for id in eligible_ids {
            deleted_files += tx.execute(
                "DELETE FROM files WHERE id=?1 AND presence='missing'
            AND NOT EXISTS(SELECT 1 FROM retention_history WHERE source_file=?1 AND (kind='quarantine' OR outcome IS NULL))
            AND NOT EXISTS(SELECT 1 FROM journal_pending WHERE file_id=?1)",
                [id],
            )? as u64;
        }
        if deleted_files > 0 {
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(PruneMissingReport {
            dry_run,
            matched_files,
            skipped_quarantined: skipped_quarantined as u64,
            deleted_files,
            sample_paths,
            ..Default::default()
        })
    }
    pub fn commit_deleted_file(&mut self, file_id: i64, journal_id: i64) -> DbResult<(u64, u64)> {
        let tx = self.conn.transaction()?;
        let now = now_utc_ns()?;
        transition_journal_state_in_tx(&tx, journal_id, JournalState::Committed, None, None, now)?;
        if tx.execute("DELETE FROM files WHERE id=?1", [file_id])? != 1 {
            return Err(DbError::InvalidInput("delete source changed".into()));
        }
        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok((0, 0))
    }
    pub fn commit_moved_file(
        &mut self,
        file_id: i64,
        dst_storage_id: &str,
        dst_rel_path: &str,
        journal_id: i64,
    ) -> DbResult<()> {
        let tx = self.conn.transaction()?;
        let now = now_utc_ns()?;
        let sk: i64 = tx.query_row(
            "SELECT storage_key FROM storage_config WHERE id=?1",
            [dst_storage_id],
            |r| r.get(0),
        )?;
        crate::repo::retention::ensure_path_not_reserved_by_retained(
            &tx,
            sk,
            dst_storage_id,
            dst_rel_path,
        )?;
        transition_journal_state_in_tx(&tx, journal_id, JournalState::Committed, None, None, now)?;
        let updated=tx.execute("UPDATE files SET presence='present',last_seen_at=?1,last_verified_at=?1,updated_at=?1 WHERE storage_key=?2 AND rel_path=?3 AND id<>?4 AND content_id=(SELECT content_id FROM files WHERE id=?4)",params![now,sk,dst_rel_path,file_id])?;
        if updated == 1 {
            tx.execute("DELETE FROM files WHERE id=?1", [file_id])?;
        } else if tx.execute(
            "UPDATE files SET storage_key=?1,rel_path=?2,updated_at=?3 WHERE id=?4",
            params![sk, dst_rel_path, now, file_id],
        )? != 1
        {
            return Err(DbError::InvalidInput("move source changed".into()));
        }
        bump_catalog_generation(&tx)?;
        tx.commit()?;
        Ok(())
    }
}
