use super::*;
use crate::repo::{
    parse_rfc3339_utc_input,
    retention::{
        close_retention_event_in_tx, ensure_path_not_reserved_by_retained,
        insert_retention_and_entity_in_tx,
    },
    transfer::parse_hash_algo,
    RetentionHistoryRow, RetentionKind as Kind, RetentionOutcome as Outcome,
};
use rusqlite::Transaction;

fn missing() -> DbError {
    DbError::InvalidInput("missing or changed retention source".into())
}

pub(super) fn begin(
    host: Option<&str>,
    tx: &Transaction<'_>,
    kind: Kind,
    x: &QuarantineRecordInput,
    last: Option<bool>,
    expires: Option<i64>,
) -> DbResult<i64> {
    let sk: i64 = tx.query_row(
        "SELECT storage_key FROM storage_config WHERE id=?1",
        [&x.orig_storage_id],
        |r| r.get(0),
    )?;
    let root:String=tx.query_row("SELECT root_path FROM storage_mounts WHERE storage_key=?1 AND (?2 IS NULL OR host_id=?2) GROUP BY storage_key HAVING count(*)=1",params![sk,host],|r|r.get(0))?;
    let held = Path::new(&x.quarantine_path)
        .strip_prefix(&root)
        .unwrap_or_else(|_| Path::new(&x.quarantine_path))
        .to_string_lossy()
        .replace('\\', "/");
    ensure_path_not_reserved_by_retained(tx, sk, &x.orig_storage_id, &held)?;
    let algo = parse_hash_algo(&x.hash_algo);
    if algo.as_str() != x.hash_algo || x.byte_size < 0 {
        return Err(missing());
    }
    let (_, id) = insert_retention_and_entity_in_tx(
        tx,
        kind,
        Some(x.file_id),
        x.asset_id,
        x.content_id,
        sk,
        &x.orig_storage_id,
        &x.orig_rel_path,
        &x.orig_role,
        &held,
        algo,
        &x.hash_hex,
        x.byte_size as u64,
        &x.reason,
        last,
        now_utc_ns()?,
        expires,
        &x.orig_role,
    )?;
    Ok(id)
}

fn hide(tx: &Transaction<'_>, x: &QuarantineRecordInput, role: &str) -> DbResult<()> {
    if tx.execute(
        "UPDATE files SET role=?1,presence='missing',updated_at=?2 WHERE id=?3 AND content_id=?4
        AND storage_key=(SELECT storage_key FROM storage_config WHERE id=?5) AND rel_path=?6",
        params![
            role,
            now_utc_ns()?,
            x.file_id,
            x.content_id,
            x.orig_storage_id,
            x.orig_rel_path
        ],
    )? != 1
    {
        return Err(missing());
    }
    Ok(())
}

fn finish(tx: Transaction<'_>, journal: Option<i64>) -> DbResult<()> {
    if let Some(id) = journal {
        transition_journal_state_in_tx(
            &tx,
            id,
            JournalState::Committed,
            None,
            None,
            now_utc_ns()?,
        )?;
    }
    bump_catalog_generation(&tx)?;
    tx.commit()?;
    Ok(())
}

impl Database {
    fn display_held_path(&self, r: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
        // A migrated absolute path is historical evidence, not a mount.
        // Only the non-mutating list commands may display it without a mount.
        let held: String = r.get(7)?;
        if Path::new(&held).is_absolute() {
            return Ok(held);
        }
        self.held_path(r)
    }

    fn held_path(&self, r: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
        let root:String=self.conn.query_row("SELECT m.root_path FROM storage_mounts m JOIN storage_config s USING(storage_key) WHERE s.id=?1 AND (?2 IS NULL OR m.host_id=?2) GROUP BY m.storage_key HAVING count(*)=1",params![r.get::<_,String>(4)?,self.host],|row|row.get(0))?;
        let held: String = r.get(7)?;
        if Path::new(&held).is_absolute() {
            return Ok(held);
        }
        crate::repo::storage::validate_safe_rel_path(&held)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        Ok(Path::new(&root).join(held).to_string_lossy().into_owned())
    }
    fn history(&self, kind: Kind, id: i64) -> DbResult<RetentionHistoryRow> {
        self.get_retention_history_by_legacy_id(kind, id)?
            .filter(|h| h.outcome.is_none())
            .ok_or_else(missing)
    }
    pub fn commit_quarantine_record(&mut self, input: &QuarantineRecordInput) -> DbResult<i64> {
        let tx = self.conn.transaction()?;
        let id = begin(
            self.host.as_deref(),
            &tx,
            Kind::Quarantine,
            input,
            None,
            None,
        )?;
        hide(&tx, input, "quarantined")?;
        finish(tx, None)?;
        Ok(id)
    }
    pub fn commit_trash_record(
        &mut self,
        input: &TrashRecordInput,
        journal: Option<i64>,
    ) -> DbResult<i64> {
        self.trash_from(None, input, journal)
    }
    pub fn commit_quarantine_to_trash(
        &mut self,
        id: i64,
        input: &TrashRecordInput,
        journal: Option<i64>,
    ) -> DbResult<i64> {
        self.trash_from(Some(id), input, journal)
    }
    fn trash_from(
        &mut self,
        previous: Option<i64>,
        x: &TrashRecordInput,
        journal: Option<i64>,
    ) -> DbResult<i64> {
        let prior = previous
            .map(|id| self.history(Kind::Quarantine, id))
            .transpose()?;
        let tx = self.conn.transaction()?;
        let input = QuarantineRecordInput {
            file_id: x.file_id,
            asset_id: x.asset_id,
            content_id: x.content_id,
            orig_storage_id: x.orig_storage_id.clone(),
            orig_rel_path: x.orig_rel_path.clone(),
            orig_role: x.orig_role.clone(),
            quarantine_path: x.trash_path.clone(),
            hash_algo: x.hash_algo.clone(),
            hash_hex: x.hash_hex.clone(),
            byte_size: x.byte_size,
            reason: x.reason.clone(),
        };
        if let Some(h) = prior {
            if h.source_content != Some(x.content_id) {
                return Err(missing());
            }
            close_retention_event_in_tx(&tx, h.event_id, Outcome::Trashed, now_utc_ns()?)?;
        } else {
            hide(&tx, &input, "trashed")?;
        }
        let id = begin(
            self.host.as_deref(),
            &tx,
            Kind::Trash,
            &input,
            Some(x.is_last_copy),
            x.expires_at
                .as_deref()
                .map(parse_rfc3339_utc_input)
                .transpose()?,
        )?;
        if previous.is_some() {
            tx.execute("UPDATE files SET role='trashed' WHERE id=?1 AND content_id=?2 AND role='quarantined' AND presence='missing'",params![x.file_id,x.content_id])?;
        }
        finish(tx, journal)?;
        Ok(id)
    }
    pub fn commit_trash_to_quarantine(
        &mut self,
        id: i64,
        path: &str,
        journal: Option<i64>,
    ) -> DbResult<i64> {
        let h = self.history(Kind::Trash, id)?;
        let tx = self.conn.transaction()?;
        close_retention_event_in_tx(&tx, h.event_id, Outcome::Quarantined, now_utc_ns()?)?;
        let x = QuarantineRecordInput {
            file_id: h.source_file.ok_or_else(missing)?,
            asset_id: h.source_asset,
            content_id: h.source_content.ok_or_else(missing)?,
            orig_storage_id: h.storage,
            orig_rel_path: h.original_path,
            orig_role: h.original_role,
            quarantine_path: path.into(),
            hash_algo: h.hash_algo.as_str().into(),
            hash_hex: h.hash_hex,
            byte_size: h.bytes as i64,
            reason: h
                .reason
                .strip_prefix("quarantine:")
                .map(str::to_owned)
                .unwrap_or_else(|| format!("trash:{}", h.reason)),
        };
        let id = begin(self.host.as_deref(), &tx, Kind::Quarantine, &x, None, None)?;
        tx.execute("UPDATE files SET role='quarantined' WHERE id=?1 AND content_id=?2 AND role='trashed' AND presence='missing'",params![x.file_id,x.content_id])?;
        finish(tx, journal)?;
        Ok(id)
    }
    pub fn commit_trash_permanent_delete(
        &mut self,
        id: i64,
        journal: Option<i64>,
    ) -> DbResult<(u64, u64)> {
        let h = self.history(Kind::Trash, id)?;
        let tx = self.conn.transaction()?;
        close_retention_event_in_tx(&tx, h.event_id, Outcome::Deleted, now_utc_ns()?)?;
        tx.execute("UPDATE files SET role='deleted' WHERE id=?1 AND content_id=?2 AND role='trashed' AND presence='missing'",params![h.source_file,h.source_content])?;
        finish(tx, journal)?;
        Ok((0, 0))
    }
    pub fn commit_trash_restore_ex(
        &mut self,
        id: i64,
        mode: &RestoreCommitMode,
        journal: Option<i64>,
    ) -> DbResult<Option<i64>> {
        self.restore_box(Kind::Trash, id, mode, journal)
    }
    pub fn commit_quarantine_restore_ex(
        &mut self,
        id: i64,
        mode: &RestoreCommitMode,
        journal: Option<i64>,
    ) -> DbResult<Option<i64>> {
        self.restore_box(Kind::Quarantine, id, mode, journal)
    }
    fn restore_box(
        &mut self,
        kind: Kind,
        id: i64,
        mode: &RestoreCommitMode,
        journal: Option<i64>,
    ) -> DbResult<Option<i64>> {
        let h = self.history(kind, id)?;
        let active = self.get_active_retention(h.event_id)?.ok_or_else(missing)?;
        let tx = self.conn.transaction()?;
        let now = now_utc_ns()?;
        let fid = apply_restore_files_update(
            &tx,
            h.source_file,
            active.asset_id,
            Some(active.content_id),
            &active.restore_role,
            if kind == Kind::Trash {
                "trashed"
            } else {
                "quarantined"
            },
            mode,
            now,
        )?;
        close_retention_event_in_tx(&tx, h.event_id, Outcome::Restored, now)?;
        finish(tx, journal)?;
        Ok(fid)
    }
}

impl Database {
    pub fn get_quarantine_record(&self, record_id: i64) -> DbResult<Option<QuarantineRecordRow>> {
        self.conn
            .query_row(
                "SELECT legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,held_path,hash_algo,hash_hex,bytes,reason,coalesce(outcome,'quarantined'),entered,restored FROM retention_history WHERE kind='quarantine' AND legacy_id=?1",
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
                        quarantine_path: self.held_path(r)?,
                        hash_algo: r.get(8)?,
                        hash_hex: r.get(9)?,
                        byte_size: r.get(10)?,
                        reason: r.get(11)?,
                        status: r.get(12)?,
                        quarantined_at: format_utc_ns(r.get(13)?),
                        restored_at: r.get::<_,Option<i64>>(14)?.map(format_utc_ns),
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_trash_record(&self, record_id: i64) -> DbResult<Option<TrashRecordRow>> {
        self.conn
            .query_row(
                "SELECT legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,held_path,hash_algo,hash_hex,bytes,reason,last_copy,coalesce(outcome,'trashed'),entered,expires,restored,deleted FROM retention_history WHERE kind='trash' AND legacy_id=?1",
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
                        trash_path: self.held_path(r)?,
                        hash_algo: r.get(8)?,
                        hash_hex: r.get(9)?,
                        byte_size: r.get(10)?,
                        reason: r.get(11)?,
                        is_last_copy: r.get::<_, i64>(12)? != 0,
                        status: r.get(13)?,
                        trashed_at: format_utc_ns(r.get(14)?),
                        expires_at: r.get::<_,Option<i64>>(15)?.map(format_utc_ns),
                        restored_at: r.get::<_,Option<i64>>(16)?.map(format_utc_ns),
                        deleted_at: r.get::<_,Option<i64>>(17)?.map(format_utc_ns),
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
        self.query_trash_records(only_active, expired_only, now_rfc3339, limit, false)
    }

    pub fn list_trash_for_display(
        &self,
        only_active: bool,
        expired_only: bool,
        now_rfc3339: &str,
        limit: Option<usize>,
    ) -> DbResult<Vec<TrashRecordRow>> {
        self.query_trash_records(only_active, expired_only, now_rfc3339, limit, true)
    }

    fn query_trash_records(
        &self,
        only_active: bool,
        expired_only: bool,
        now_rfc3339: &str,
        limit: Option<usize>,
        display_only: bool,
    ) -> DbResult<Vec<TrashRecordRow>> {
        let mut sql = String::from(
            "SELECT legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,held_path,hash_algo,hash_hex,bytes,reason,last_copy,coalesce(outcome,'trashed'),entered,expires,restored,deleted FROM retention_history WHERE kind='trash'",
        );
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if only_active {
            sql.push_str(" AND outcome IS NULL");
        }
        if expired_only {
            sql.push_str(" AND expires IS NOT NULL AND expires <= ?");
            binds.push(parse_rfc3339_utc_input(now_rfc3339)?.into());
        }
        sql.push_str(" ORDER BY legacy_id DESC");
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
                trash_path: if display_only {
                    self.display_held_path(r)?
                } else {
                    self.held_path(r)?
                },
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                byte_size: r.get(10)?,
                reason: r.get(11)?,
                is_last_copy: r.get::<_, i64>(12)? != 0,
                status: r.get(13)?,
                trashed_at: format_utc_ns(r.get(14)?),
                expires_at: r.get::<_, Option<i64>>(15)?.map(format_utc_ns),
                restored_at: r.get::<_, Option<i64>>(16)?.map(format_utc_ns),
                deleted_at: r.get::<_, Option<i64>>(17)?.map(format_utc_ns),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_quarantine_records(
        &self,
        only_active: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<QuarantineRecordRow>> {
        self.query_quarantine_records(only_active, limit, false)
    }

    pub fn list_quarantine_for_display(
        &self,
        only_active: bool,
        limit: Option<usize>,
    ) -> DbResult<Vec<QuarantineRecordRow>> {
        self.query_quarantine_records(only_active, limit, true)
    }

    fn query_quarantine_records(
        &self,
        only_active: bool,
        limit: Option<usize>,
        display_only: bool,
    ) -> DbResult<Vec<QuarantineRecordRow>> {
        let mut sql = String::from(
            "SELECT legacy_id,source_file,source_asset,source_content,storage,original_path,original_role,held_path,hash_algo,hash_hex,bytes,reason,coalesce(outcome,'quarantined'),entered,restored FROM retention_history WHERE kind='quarantine'",
        );
        if only_active {
            sql.push_str(" AND outcome IS NULL");
        }
        sql.push_str(" ORDER BY legacy_id DESC");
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
                quarantine_path: if display_only {
                    self.display_held_path(r)?
                } else {
                    self.held_path(r)?
                },
                hash_algo: r.get(8)?,
                hash_hex: r.get(9)?,
                byte_size: r.get(10)?,
                reason: r.get(11)?,
                status: r.get(12)?,
                quarantined_at: format_utc_ns(r.get(13)?),
                restored_at: r.get::<_, Option<i64>>(14)?.map(format_utc_ns),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn trash_summary(&self, now_rfc3339: &str) -> DbResult<TrashSummary> {
        self.conn
            .query_row(
                "SELECT
                    COUNT(*),
                    COALESCE(SUM(bytes), 0),
                    COALESCE(SUM(CASE WHEN expires IS NOT NULL AND expires <= ?1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN expires IS NOT NULL AND expires <= ?1 THEN bytes ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN last_copy != 0 THEN 1 ELSE 0 END), 0)
                 FROM retention_history WHERE kind='trash' AND outcome IS NULL",
                params![parse_rfc3339_utc_input(now_rfc3339)?],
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
fn apply_restore_files_update(
    tx: &rusqlite::Transaction<'_>,
    file_id: Option<i64>,
    asset_id: Option<i64>,
    content_id: Option<i64>,
    orig_role: &str,
    expected_hidden_role: &str,
    mode: &RestoreCommitMode,
    now: i64,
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
            Err(missing())
        }
        RestoreCommitMode::VaultPath(dest) => {
            let existing_at_dest: Option<i64> = tx
                .query_row(
                    "SELECT id FROM files WHERE storage_key = (SELECT storage_key FROM storage_config WHERE id=?1) AND rel_path = ?2",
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
                     SET storage_key = (SELECT storage_key FROM storage_config WHERE id=?1), rel_path = ?2, file_name = ?3, file_stem = ?4, ext = ?5,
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
                    storage_key, rel_path, file_name, file_stem, ext,
                    byte_size, mtime_ns, ctime_ns, content_id, asset_id,
                    role, presence, last_seen_at, last_verified_at, created_at, updated_at
                 ) VALUES ((SELECT storage_key FROM storage_config WHERE id=?1), ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, 'present', ?11, ?11, ?11, ?11)",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_quarantine_protects_missing_rows_and_display_does_not_grant_access() {
        let mut db = Database::open_in_memory().unwrap().with_host("unmounted");
        db.conn.execute_batch(
            "INSERT INTO storage_config(storage_key,id,media_type,tier,created_at,updated_at,retired)
             VALUES (1,'hot','ssd','hot',1,1,0);
             INSERT INTO files(id,storage_key,rel_path,file_name,file_stem,ext,byte_size,mtime_ns,
                               role,presence,created_at,updated_at)
             VALUES (1,1,'a.jpg','a.jpg','a','.jpg',5,1,'deleted','missing',1,1),
                    (2,1,'b.jpg','b.jpg','b','.jpg',5,1,'original','missing',1,1);"
        ).unwrap();
        let absolute = std::env::temp_dir().join("held.jpg");
        for (kind, outcome) in [("quarantine", "trashed"), ("trash", "deleted")] {
            db.conn.execute(
                "INSERT INTO retention_history(kind,legacy_id,source_file,source_content,storage,original_path,
                    original_role,held_path,last_copy,hash_algo,hash_hex,bytes,reason,entered,outcome)
                 VALUES (?1,1,1,1,'hot','a.jpg','original',?2,0,'blake3','abc',5,'test',1,?3)",
                params![kind,absolute.to_string_lossy(),outcome]
            ).unwrap();
        }
        assert_eq!(
            db.list_quarantine_for_display(false, None).unwrap()[0].quarantine_path,
            absolute.to_string_lossy()
        );
        assert!(db.list_quarantine_records(false, None).is_err());
        assert!(db.list_trash_records(false, false, "", None).is_err());
        assert_eq!(
            db.list_trash_for_display(false, false, "", None)
                .unwrap()
                .len(),
            1
        );
        for dry_run in [true, false] {
            let report = db
                .prune_missing(&PruneMissingFilter::default(), dry_run)
                .unwrap();
            assert_eq!((report.matched_files, report.skipped_quarantined), (1, 1));
            assert_eq!(report.deleted_files, u64::from(!dry_run));
        }
        assert!(db
            .get_file_role_and_presence("hot", "a.jpg")
            .unwrap()
            .is_some());
        assert!(db
            .get_file_role_and_presence("hot", "b.jpg")
            .unwrap()
            .is_none());
    }
}
