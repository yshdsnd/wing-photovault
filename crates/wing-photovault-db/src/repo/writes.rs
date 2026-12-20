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
            journal::commit_journal_in_tx(&tx, jid, None, now)?;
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

        journal::commit_journal_in_tx(&tx, journal_id, Some(actual_hash), now)?;

        let resolve_note =
            format!("resolved via resolve-conflict --mode use-backup (quarantine #{qrec_id})");
        if let Some(fid) = failed_journal_id {
            journal::resolve_failed_journal_by_id_in_tx(&tx, fid, &resolve_note, now)?;
        }
        // Also close any matching failed backup/copy journal entries for this exact file
        journal::resolve_failed_journals_for_src_in_tx(
            &tx,
            &quarantine_input.orig_storage_id,
            &quarantine_input.orig_rel_path,
            None,
            &resolve_note,
            now,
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

        journal::commit_journal_in_tx(&tx, journal_id, None, now)?;

        let resolve_note =
            format!("resolved via resolve-conflict --mode rename-src (renamed to {new_rel_path})");
        if let Some(fid) = failed_journal_id {
            journal::resolve_failed_journal_by_id_in_tx(&tx, fid, &resolve_note, now)?;
        }
        journal::resolve_failed_journals_for_src_in_tx(
            &tx,
            storage_id,
            &old_rel_path,
            Some(journal_id),
            &resolve_note,
            now,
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

        // Reserve the writer before evaluating protection and replacement evidence.
        // Preview uses the same queries in a single read snapshot.
        let tx = self.conn.transaction_with_behavior(if dry_run {
            rusqlite::TransactionBehavior::Deferred
        } else {
            rusqlite::TransactionBehavior::Immediate
        })?;
        let now = now_utc_ns()?;
        let cutoff = now - 30 * 86_400_000_000_000_i64;
        let mut report = PruneMissingReport {
            dry_run,
            ..Default::default()
        };
        let cap = filter.max_delete.filter(|&n| n > 0).unwrap_or(usize::MAX);
        let samples = filter.sample_limit.unwrap_or(usize::MAX);
        let mut ids = Vec::new();
        {
            let mut stmt = tx.prepare(&format!(
                "SELECT f.id,s.id,f.rel_path,f.storage_key,f.content_id,f.byte_size,
                    EXISTS(SELECT 1 FROM retention_history h WHERE h.source_file=f.id
                           AND (h.kind='quarantine' OR h.outcome IS NULL))
                    OR EXISTS(SELECT 1 FROM journal_pending p WHERE p.file_id=f.id)
                 FROM files f JOIN storage_config s USING(storage_key) {where_clause}
                 ORDER BY s.id,f.rel_path"
            ))?;
            let mut copies = tx.prepare(
                "SELECT s.id,g.rel_path,g.storage_key,s.tier='backup' OR g.role='backup',
                    CASE
                      WHEN s.retired<>0 THEN 'storage retired'
                      WHEN p.state IS NULL THEN 'no probe on this host'
                      WHEN p.state='offline' THEN 'storage offline'
                      WHEN p.state<>'online' THEN 'storage probe failed'
                      WHEN length(trim(s.volume_id))>0 AND p.detected_id IS NULL THEN 'volume marker missing'
                      WHEN length(trim(s.volume_id))>0 AND trim(s.volume_id)<>p.detected_id THEN 'volume ID mismatch'
                      WHEN p.checked_at NOT BETWEEN ?3 AND ?4 THEN 'storage probe outside 30-day window'
                      WHEN g.presence<>'present' THEN 'file unconfirmed'
                      WHEN g.last_seen_at IS NULL THEN 'file never observed'
                      WHEN g.last_seen_at NOT BETWEEN ?3 AND ?4 THEN 'file observation outside 30-day window'
                      WHEN g.last_verified_at IS NULL OR g.last_verified_at NOT BETWEEN 1 AND ?4
                        THEN 'no valid verification timestamp'
                      WHEN g.byte_size<>?2 OR c.byte_size<>?2 THEN 'size mismatch'
                      WHEN c.hash_algo NOT IN ('blake3','sha256') OR length(c.hash_hex)<>64
                        OR c.hash_hex GLOB '*[^0-9a-fA-F]*' THEN 'invalid content hash'
                      WHEN EXISTS(SELECT 1 FROM journal_pending j WHERE j.file_id=g.id) THEN 'operation pending'
                      ELSE NULL
                    END
                 FROM files g JOIN storage_config s USING(storage_key)
                 JOIN contents c ON c.id=g.content_id
                 LEFT JOIN mount_probe p ON p.storage_key=g.storage_key AND p.host_id=?5
                 WHERE g.content_id=?1 AND g.presence IN ('present','unconfirmed')
                 AND g.role NOT IN ('deleted','trashed','quarantined')
                 ORDER BY s.id,g.rel_path",
            )?;
            let mut rows = stmt.query(rusqlite::params_from_iter(bind_values))?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let sk: i64 = row.get(3)?;
                let mut sample = MissingSample {
                    path: format!("{}:/{}", row.get::<_, String>(1)?, row.get::<_, String>(2)?),
                    ..Default::default()
                };
                let mut matches = copies.query(params![
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, i64>(5)?,
                    cutoff,
                    now,
                    self.host
                ])?;
                while let Some(copy) = matches.next()? {
                    let slot = if let Some(reason) = copy.get::<_, Option<String>>(4)? {
                        // Keep the reason paired with the first representative path.
                        sample.unverified_reason.get_or_insert(reason);
                        &mut sample.offline_or_unverified
                    } else if copy.get::<_, bool>(3)? {
                        &mut sample.backup
                    } else if copy.get::<_, i64>(2)? == sk {
                        &mut sample.same_storage
                    } else {
                        &mut sample.other_storage
                    };
                    if slot.is_none() {
                        *slot = Some(format!(
                            "{}:/{}",
                            copy.get::<_, String>(0)?,
                            copy.get::<_, String>(1)?
                        ));
                    }
                }
                let known = sample.same_storage.is_some()
                    || sample.other_storage.is_some()
                    || sample.backup.is_some();
                let retained = row.get::<_, bool>(6)?;
                let eligible = !retained && (known || filter.include_unverified);
                if !filter.statuses.is_empty()
                    && !filter.statuses.iter().any(|status| match status {
                        MissingStatus::Known => known,
                        MissingStatus::Unverified => {
                            !known && sample.offline_or_unverified.is_some()
                        }
                        MissingStatus::Lost => !known && sample.offline_or_unverified.is_none(),
                        MissingStatus::Eligible => eligible,
                        MissingStatus::Protected => !eligible,
                    })
                {
                    continue;
                }
                report.total_missing += 1;
                if known {
                    report.known_copy += 1;
                } else if sample.offline_or_unverified.is_some() {
                    report.unverified_only += 1;
                } else {
                    report.no_copy += 1;
                }
                if retained {
                    report.skipped_quarantined += 1;
                    sample.protection = Some("retention/pending".into());
                } else if !eligible {
                    report.protected_by_copy_policy += 1;
                    sample.protection = Some("no verified copy".into());
                } else {
                    report.matched_files += 1;
                    if ids.len() < cap {
                        ids.push(id);
                        sample.selected = true;
                        if report.sample_paths.len() < samples {
                            report.sample_paths.push(sample.path.clone());
                        }
                    }
                }
                if report.samples.len() < samples {
                    report.samples.push(sample);
                } else if filter.max_delete.is_some() && sample.selected {
                    // A protected row must not hide the actual target of --limit 1.
                    if let Some(slot) = report.samples.iter_mut().rev().find(|s| !s.selected) {
                        *slot = sample;
                    }
                }
            }
        }
        report.selected = ids.len() as u64;
        if !dry_run && !ids.is_empty() {
            for id in ids {
                report.deleted_files += tx
                    .execute("DELETE FROM files WHERE id=?1 AND presence='missing'", [id])?
                    as u64;
            }
            bump_catalog_generation(&tx)?;
        }
        tx.commit()?;
        Ok(report)
    }
    pub fn commit_deleted_file(&mut self, file_id: i64, journal_id: i64) -> DbResult<(u64, u64)> {
        let tx = self.conn.transaction()?;
        let now = now_utc_ns()?;
        journal::commit_journal_in_tx(&tx, journal_id, None, now)?;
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
        let sk = storage::lookup_storage_key(&tx, dst_storage_id)?;
        crate::repo::retention::ensure_path_not_reserved_by_retained(
            &tx,
            sk,
            dst_storage_id,
            dst_rel_path,
        )?;
        journal::commit_journal_in_tx(&tx, journal_id, None, now)?;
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
